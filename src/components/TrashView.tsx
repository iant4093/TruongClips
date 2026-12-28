import { purgeDrafts } from '../lib/editDrafts';
import { cameraTrack } from '../lib/framing';
import React, { useEffect, useState } from 'react';
import { RotateCcw, Trash2 } from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';

export const TrashView: React.FC = () => {
  const { trashedClips, config, refreshLibrary, pushToast } = useStudioStore();
  const [confirmAction, setConfirmAction] = useState<
    { kind: 'single'; clipId: string; name: string } | { kind: 'all'; count: number } | null
  >(null);
  const [deleteFilesOnDisk, setDeleteFilesOnDisk] = useState(true);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!confirmAction) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setConfirmAction(null);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [confirmAction]);

  const handleRestore = async (clipId: string) => {
    if (busy) return;
    setBusy(true);
    try {
      if (await api.restoreClip(clipId)) pushToast('success', 'Clip restored.');
      else pushToast('info', 'That clip is no longer in Recently Deleted.');
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      await refreshLibrary();
      setBusy(false);
    }
  };

  const hasCamera =
    !!confirmAction &&
    trashedClips.some(
      (c) =>
        (confirmAction.kind === 'all' || c.id === confirmAction.clipId) &&
        !!cameraTrack(c.health_json),
    );
  const handleConfirm = async () => {
    if (!confirmAction || busy) return;
    const target = confirmAction;
    const removeDisk = deleteFilesOnDisk;
    setConfirmAction(null);
    setDeleteFilesOnDisk(true);
    setBusy(true);

    try {
      if (target.kind === 'single') {
        const deleted = await api.permanentlyDeleteClip(target.clipId, removeDisk);
        if (deleted) {
          purgeDrafts(target.clipId);
          pushToast(
            'info',
            removeDisk ? 'Clip deleted.' : 'Removed from TruongClips. Files kept on disk.',
          );
        } else {
          pushToast('info', 'That clip is already gone.');
        }
      } else {
        const count = await api.emptyTrash(removeDisk);
        const remaining = new Set((await api.listTrashedClips()).map((c) => c.id));
        for (const clip of trashedClips) if (!remaining.has(clip.id)) purgeDrafts(clip.id);
        pushToast(
          'info',
          removeDisk
            ? `Deleted ${count} ${count === 1 ? 'clip' : 'clips'}.`
            : `Removed ${count} ${count === 1 ? 'clip' : 'clips'}. The files are still on disk.`,
        );
      }
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      await refreshLibrary();
      setBusy(false);
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          <h2>Recently Deleted</h2>
          <div className="view-subtitle">
            Kept for {config?.trash_retention_days ?? 30} days, then deleted for good
          </div>
        </div>
        {trashedClips.length > 0 && (
          <div className="view-actions">
            <button
              type="button"
              className="button button-danger"
              disabled={busy}
              onClick={() => {
                setDeleteFilesOnDisk(true);
                setConfirmAction({ kind: 'all', count: trashedClips.length });
              }}
            >
              <Trash2 size={14} /> Delete All Now
            </button>
          </div>
        )}
      </div>

      {trashedClips.length === 0 ? (
        <div className="empty-state">
          <Trash2 size={28} />
          <div className="empty-state-title">Nothing here</div>
          <div className="empty-state-description">
            Deleted clips wait here so you can restore them.
          </div>
        </div>
      ) : (
        <div className="card">
          {trashedClips.map((clip) => (
            <div key={clip.id} className="folder-row">
              <div className="stack">
                <strong>{clip.game_name}</strong>
                <span className="muted" title={clip.file_path}>
                  {clip.file_path.split(/[\\/]/).pop()}
                </span>
              </div>
              <div className="row" style={{ gap: 8 }}>
                <button
                  type="button"
                  className="button"
                  disabled={busy}
                  onClick={() => void handleRestore(clip.id)}
                >
                  <RotateCcw size={13} /> Restore
                </button>
                <button
                  type="button"
                  className="button button-danger-quiet"
                  disabled={busy}
                  onClick={() => {
                    setDeleteFilesOnDisk(true);
                    setConfirmAction({ kind: 'single', clipId: clip.id, name: clip.game_name });
                  }}
                >
                  Delete Now
                </button>
              </div>
            </div>
          ))}
        </div>
      )}

      {confirmAction && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-labelledby="trash-confirm-title"
        >
          <div className="panel confirm-dialog">
            <h3 id="trash-confirm-title">
              {confirmAction.kind === 'all'
                ? `Delete ${confirmAction.count} ${confirmAction.count === 1 ? 'clip' : 'clips'} for good?`
                : `Delete "${confirmAction.name}" for good?`}
            </h3>
            <p>You can&apos;t undo this.</p>
            <label className="row" style={{ gap: 8, cursor: 'pointer', marginBottom: 8 }}>
              <input
                type="checkbox"
                checked={deleteFilesOnDisk}
                onChange={(e) => setDeleteFilesOnDisk(e.target.checked)}
              />
              <span>
                {hasCamera
                  ? 'Delete gameplay and facecam files'
                  : confirmAction.kind === 'all'
                    ? 'Also delete video files'
                    : 'Also delete the video file'}
              </span>
            </label>
            <div className="confirm-actions">
              <button
                type="button"
                className="button"
                autoFocus
                onClick={() => setConfirmAction(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="button button-danger"
                disabled={busy}
                onClick={() => void handleConfirm()}
              >
                Delete
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
