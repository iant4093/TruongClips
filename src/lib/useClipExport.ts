import { useState } from 'react';
import * as api from './tauri';
import type { ClipEditPayload, ExportPreset } from '../types/ipc';

/** A stop request belongs to one invocation, even if the same clip is reopened. */
export function useClipExport() {
  const [active, setActive] = useState<string | null>(null);
  const [stopping, setStopping] = useState(false);

  const run = async (clipId: string, preset: ExportPreset, path: string, edit: ClipEditPayload) => {
    const id = crypto.getRandomValues(new Uint32Array(4)).join('-');
    setActive(id);
    setStopping(false);
    try {
      const job = await api.enqueueAndRunExport(id, clipId, preset, path, edit);
      if (job.status !== 'completed')
        throw new Error(job.error_message ?? 'Export did not finish.');
      return job.output_path || path;
    } finally {
      setActive((current) => (current === id ? null : current));
    }
  };

  const cancel = async () => {
    if (!active || stopping) return;
    setStopping(true);
    try {
      if (!(await api.cancelExport(active))) setStopping(false);
    } catch {
      setStopping(false);
    }
  };
  return { run, cancel, running: active !== null, stopping };
}

// A fresh manual click can replace the clipboard. A background completion
// may do so only if nothing has changed since that click.
export async function copyPreparedFile(path: string, revision?: number | null) {
  if (revision !== undefined) {
    if (revision === null || revision !== (await api.clipboardRevision().catch(() => null)))
      return false;
    await api.copyFileToClipboard(path, revision);
  } else {
    await api.copyFileToClipboard(path);
  }
  return true;
}
