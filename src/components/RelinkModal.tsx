import React, { useEffect, useState } from 'react';
import { FolderSearch, HardDrive, Link2, X } from 'lucide-react';
import * as api from '../lib/tauri';
import type { MissingClipsReport, RelinkPreview } from '../types/ipc';

interface RelinkModalProps {
  initialReport?: MissingClipsReport | null;
  onClose: () => void;
  onRelinked: (relinkedCount: number, stillMissing: number) => void;
  onError: (message: string) => void;
}

export const RelinkModal: React.FC<RelinkModalProps> = ({
  initialReport,
  onClose,
  onRelinked,
  onError,
}) => {
  const [report, setReport] = useState<MissingClipsReport | null>(initialReport ?? null);
  const [checking, setChecking] = useState(!initialReport);
  const [preview, setPreview] = useState<RelinkPreview | null>(null);
  const [scanning, setScanning] = useState(false);
  const [applying, setApplying] = useState(false);

  useEffect(() => {
    if (initialReport) return;
    let cancelled = false;
    setChecking(true);
    api
      .checkMissingClips()
      .then((res) => {
        if (!cancelled) setReport(res);
      })
      .catch((err) => {
        if (!cancelled) onError(String(err));
      })
      .finally(() => {
        if (!cancelled) setChecking(false);
      });
    return () => {
      cancelled = true;
    };
  }, [initialReport, onError]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !applying) onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [applying, onClose]);

  const handleChooseFolder = async () => {
    if (scanning || applying) return;
    try {
      const folder = await api.pickFolder('Select the folder where your clips moved');
      if (!folder) return;
      setScanning(true);
      const res = await api.previewRelinkFolder(folder);
      setPreview(res);
    } catch (err) {
      onError(String(err));
    } finally {
      setScanning(false);
    }
  };

  const handleApply = async () => {
    if (!preview || preview.matched_count === 0 || applying) return;
    setApplying(true);
    try {
      const res = await api.applyRelinkFolder(preview.folder_path);
      onRelinked(res.relinked_count, res.still_missing_count);
      onClose();
    } catch (err) {
      onError(String(err));
    } finally {
      setApplying(false);
    }
  };

  const missingCount = report?.missing_count ?? 0;

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Locate Moved Clips"
      onClick={() => !applying && onClose()}
    >
      <div className="modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="row-between" style={{ marginBottom: 12 }}>
          <div className="row" style={{ gap: 8 }}>
            <HardDrive size={16} />
            <h3 style={{ margin: 0, fontSize: 16 }}>Locate Moved Clips</h3>
          </div>
          <button
            type="button"
            className="icon-button"
            disabled={applying}
            aria-label="Close"
            onClick={onClose}
          >
            <X size={15} />
          </button>
        </div>

        {checking ? (
          <div className="muted" style={{ fontSize: 13, padding: '12px 0' }}>
            Checking clip files on disk…
          </div>
        ) : missingCount === 0 ? (
          <div className="stack-md">
            <div style={{ fontSize: 13 }}>
              All clips in your library are found on disk. Nothing needs relinking.
            </div>
            <div className="row" style={{ justifyContent: 'flex-end' }}>
              <button type="button" className="button button-primary" onClick={onClose}>
                Done
              </button>
            </div>
          </div>
        ) : (
          <div className="stack-md">
            <div className="muted" style={{ fontSize: 12.5 }}>
              <strong>
                {missingCount} {missingCount === 1 ? 'clip' : 'clips'}
              </strong>{' '}
              {missingCount === 1 ? 'has' : 'have'} missing files. Choose the new clips folder.
              {!!report?.missing_cameras && (
                <p>
                  {report.missing_cameras} missing facecam{' '}
                  {report.missing_cameras === 1 ? 'file' : 'files'}. Keep the .truongclips-facecam
                  folder beside your gameplay videos.
                </p>
              )}
            </div>

            {!preview && report && report.sample_paths.length > 0 && (
              <div className="relink-sample-box">
                <div className="muted" style={{ fontSize: 11, marginBottom: 4 }}>
                  Missing paths (examples):
                </div>
                {report.sample_paths.map((p) => (
                  <div key={p} className="mono muted relink-path-line" title={p}>
                    {p}
                  </div>
                ))}
              </div>
            )}

            <div className="row-between" style={{ gap: 8 }}>
              <span className="mono muted" style={{ fontSize: 11.5, overflowWrap: 'anywhere' }}>
                {preview ? preview.folder_path : 'No folder selected yet'}
              </span>
              <button
                type="button"
                className="button"
                disabled={scanning || applying}
                onClick={() => void handleChooseFolder()}
              >
                <FolderSearch size={13} /> {scanning ? 'Scanning…' : 'Choose Folder…'}
              </button>
            </div>

            {preview && (
              <div className="relink-sample-box">
                <div style={{ fontSize: 12.5, fontWeight: 600, marginBottom: 6 }}>
                  {preview.matched_count === 0
                    ? 'No matching clips found in that folder.'
                    : `Found ${preview.matched_count} of ${preview.total_missing} missing ${preview.total_missing === 1 ? 'clip' : 'clips'}`}
                </div>
                {!!preview.incomplete_pairs && (
                  <div role="status" className="camera-error">
                    {preview.incomplete_pairs}{' '}
                    {preview.incomplete_pairs === 1 ? 'clip needs' : 'clips need'} a matching
                    gameplay and facecam file. Copy the original .truongclips-facecam folder
                    alongside the videos and try again.
                  </div>
                )}
                {preview.sample_matches.length > 0 && (
                  <div className="stack" style={{ gap: 4, maxHeight: 170, overflowY: 'auto' }}>
                    {preview.sample_matches.map((m) => (
                      <div key={m.clip_id} className="relink-match-row">
                        <strong style={{ fontSize: 11.5 }}>{m.label}</strong>
                        <span className="mono muted relink-path-line" title={m.new_path}>
                          → {m.new_path}
                        </span>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}

            <div className="row" style={{ justifyContent: 'flex-end', gap: 8 }}>
              <button type="button" className="button" disabled={applying} onClick={onClose}>
                Cancel
              </button>
              <button
                type="button"
                className="button button-primary"
                disabled={!preview || preview.matched_count === 0 || applying}
                onClick={() => void handleApply()}
              >
                <Link2 size={13} />{' '}
                {applying
                  ? 'Relinking…'
                  : preview && preview.matched_count > 0
                    ? `Relink ${preview.matched_count} ${preview.matched_count === 1 ? 'Clip' : 'Clips'}`
                    : 'Relink Clips'}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
};
