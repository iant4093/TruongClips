import React from 'react';
import { RotateCcw, Trash2 } from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';

export const TrashView: React.FC = () => {
  const { trashedClips, config, refreshLibrary, pushToast } = useStudioStore();

  const handleRestore = async (clipId: string) => {
    try {
      await api.restoreClip(clipId);
      pushToast('success', 'Clip restored to Library.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handlePermanentDelete = async (clipId: string) => {
    try {
      await api.permanentlyDeleteClip(clipId, false);
      pushToast('info', 'Removed clip permanently from index.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleEmptyTrash = async () => {
    try {
      const count = await api.emptyTrash(false);
      pushToast('info', `Emptied ${count} clip(s) from Recently Deleted.`);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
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
              onClick={() => void handleEmptyTrash()}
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
                  onClick={() => void handleRestore(clip.id)}
                >
                  <RotateCcw size={13} /> Restore
                </button>
                <button
                  type="button"
                  className="button button-danger-quiet"
                  onClick={() => void handlePermanentDelete(clip.id)}
                >
                  Permanent Delete
                </button>
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};
