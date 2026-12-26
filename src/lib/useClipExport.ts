import { useState } from 'react';
import * as api from './tauri';
import type { ClipEditPayload, ExportPreset } from '../types/ipc';

export type PreparedFile = { path: string; stamp?: string };
export const preparedFileChanged = (error: unknown) => String(error) === 'prepared_file_changed';

/** A stop request belongs to one invocation, even if the same clip is reopened. */
export function useClipExport() {
  const [active, setActive] = useState<string | null>(null);
  const [stopping, setStopping] = useState(false);

  const [time, setTime] = useState<{ id: string; ms: number } | null>(null);
  const run = async (
    clipId: string,
    preset: ExportPreset,
    path: string,
    edit: ClipEditPayload,
    trackTime = false,
  ) => {
    const id = crypto.getRandomValues(new Uint32Array(4)).join('-');
    setActive(id);
    setStopping(false);
    try {
      const job = await api.enqueueAndRunExport(
        id,
        clipId,
        preset,
        path,
        edit,
        trackTime ? (ms) => setTime({ id, ms }) : undefined,
      );
      if (job.status !== 'completed')
        throw new Error(job.error_message ?? 'Export did not finish.');
      return { path: job.output_path || path, stamp: job.stamp ?? undefined };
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
  return {
    run,
    cancel,
    running: active !== null,
    stopping,
    elapsedMs: time?.id === active ? time.ms : null,
  };
}

// A fresh manual click can replace the clipboard. A background completion
// may do so only if nothing has changed since that click.
export async function copyPreparedFile(file: PreparedFile, revision?: number | null) {
  if (revision !== undefined) {
    if (revision === null || revision !== (await api.clipboardRevision().catch(() => null)))
      return false;
  }
  if (file.stamp) await api.copyFileToClipboard(file.path, revision, file.stamp);
  else await api.copyFileToClipboard(file.path, revision);
  return true;
}
