import React, { useEffect, useState } from 'react';
import { RotateCcw, Trash2 } from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';

export const TrashView: React.FC = () => {
  const { trashedClips, config, refreshLibrary, pushToast } = useStudioStore();
  const [confirmAction, setConfirmAction] = useState<
    | { kind: 'single'; clipId: string; name: string }
    | { kind: 'all'; count: number }
    | null
  >(null);
  const [deleteFilesOnDisk, setDeleteFilesOnDisk] = useState(false);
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
      await api.restoreClip(clipId);
      pushToast('success', 'Clip restored to Library.');
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      await refreshLibrary();
      setBusy(false);
    }
  };

  const handleConfirm = async () => {
    if (!confirmAction || busy) return;
    const target = confirmAction;
    const removeDisk = deleteFilesOnDisk;
    setConfirmAction(null);
    setDeleteFilesOnDisk(false);
    setBusy(true);

    try {
      if (target.kind === 'single') {
        const deleted = await api.permanentlyDeleteClip(target.clipId, removeDisk);
        if (deleted) {
          pushToast(
            'info',
            removeDisk
              ? 'Permanently deleted clip from library and disk.'
              : 'Removed clip from library index (file kept on disk).',
          );
        } else {
          pushToast('info', 'Clip was already restored or removed.');
        }
      } else {
        const count = await api.emptyTrash(removeDisk);
        pushToast(
          'info',
          removeDisk
            ? `Permanently deleted ${count} clip(s) from library and disk.`
            : `Removed ${count} clip(s) from library index (files kept on disk).`,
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
            Clips stay recoverable for {config?.trash_retention_days ?? 30} days before automatic
            purge
          </div>
        </div>
        {trashedClips.length > 0 && (
          <div className="view-actions">
            <button
              type="button"
              className="button button-danger"
              disabled={busy}
              onClick={() => {
                setDeleteFilesOnDisk(false);
                setConfirmAction({ kind: 'all', count: trashedClips.length });
              }}
            >
              <Trash2 size={14} /> Empty Trash
            </button>
          </div>
        )}
      </div>

      {trashedClips.length === 0 ? (
        <div className="empty-state">
          <Trash2 size={28} />
          <div className="empty-state-title">Trash is empty</div>
          <div className="empty-state-description">
            Deleted clips can be restored in place or permanently purged here.
          </div>
        </div>
      ) : (
        <div className="card">
          {trashedClips.map((clip) => (
            <div key={clip.id} className="folder-row">
              <div className="stack">
                <strong>{clip.game_name}</strong>
                <span className="mono muted">{clip.file_path}</span>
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
                    setDeleteFilesOnDisk(false);
                    setConfirmAction({ kind: 'single', clipId: clip.id, name: clip.game_name });
                  }}
                >
                  Permanent Delete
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
                ? `Empty ${confirmAction.count} Clip(s) from Trash?`
                : `Permanently Delete "${confirmAction.name}"?`}
            </h3>
            <p>
              This action removes the clip entry from your TruongClips library permanently and
              cannot be undone.
            </p>
            <label className="row" style={{ gap: 8, cursor: 'pointer', marginBottom: 8 }}>
              <input
                type="checkbox"
                checked={deleteFilesOnDisk}
                onChange={(e) => setDeleteFilesOnDisk(e.target.checked)}
              />
              <span>Also delete original video file(s) from disk to free space</span>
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
                Confirm Delete
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
