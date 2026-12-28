import { useState } from 'react';
import { create } from 'zustand';
import * as api from './tauri';
import type { ClipEditPayload, ExportPreset, ExportJobRecord } from '../types/ipc';

export type PreparedFile = {
  path: string;
  stamp?: string;
  playback?: api.PlaybackTicket;
  temporary?: boolean;
};
export const preparedFileChanged = (error: unknown) => String(error) === 'prepared_file_changed';

interface Request {
  clipId: string;
  preset: ExportPreset;
  edit: ClipEditPayload;
  sourceRevision?: string;
  durationMs?: number;
}
interface Run {
  id: string;
  job?: ExportJobRecord;
  stopping: boolean;
  elapsedMs?: number;
  durationMs?: number;
}

interface Jobs {
  active: Record<string, Run>;
  retries: Record<string, Request>;
}

// The editor can unmount during an encode. Keep its handle and progress until
// completion, and a bounded, in-memory retry snapshot for failed jobs only.
export const useExportJobs = create<Jobs>(() => ({ active: {}, retries: {} }));
function update(id: string, patch: Partial<Run>) {
  useExportJobs.setState(({ active }) =>
    active[id] ? { active: { ...active, [id]: { ...active[id], ...patch } } } : {},
  );
}

export async function cancelRun(id: string) {
  const run = useExportJobs.getState().active[id];
  if (!run || run.stopping) return;
  update(id, { stopping: true });
  try {
    if (await api.cancelExport(id)) return;
  } catch {
    /* Keep the controls available until the worker confirms. */
  }
  update(id, { stopping: false });
}
export function jobPercent(run?: Run) {
  if (run?.elapsedMs == null || !run.durationMs) return undefined;
  return Math.min(99, Math.floor((run.elapsedMs * 100) / run.durationMs));
}

/** A stop request belongs to one invocation, even if the same clip is reopened. */
export function useClipExport() {
  const [current, setCurrent] = useState('');
  const active = useExportJobs((s) => s.active[current]);
  const run = async (
    clipId: string,
    preset: ExportPreset,
    path: string,
    edit: ClipEditPayload,
    { durationMs, ...options }: api.ExportOptions & { durationMs?: number } = {},
  ): Promise<PreparedFile> => {
    const id = crypto.getRandomValues(new Uint32Array(4)).join('-');
    useExportJobs.setState(({ active }) => ({
      active: { ...active, [id]: { id, stopping: false, durationMs } },
    }));
    setCurrent(id);
    try {
      const job = await api.enqueueAndRunExport(
        id,
        clipId,
        preset,
        path,
        edit,
        (value) => update(id, typeof value === 'number' ? { elapsedMs: value } : { job: value }),
        options,
      );
      if (job.status !== 'completed')
        throw new Error(job.error_message ?? 'Export did not finish.');
      return {
        path: job.output_path || path,
        stamp: job.stamp ?? undefined,
        playback: job.playback ?? undefined,
        temporary: options.previewOnly,
      };
    } catch (error) {
      const job = useExportJobs.getState().active[id]?.job;
      if (job && options.sourceRevision && !options.previewOnly) {
        const request = {
          clipId,
          preset,
          edit,
          durationMs,
          sourceRevision: options.sourceRevision,
        };
        useExportJobs.setState(({ retries }) => ({
          retries: { ...Object.fromEntries(Object.entries(retries).slice(-19)), [job.id]: request },
        }));
      }
      throw error;
    } finally {
      const active = { ...useExportJobs.getState().active };
      delete active[id];
      useExportJobs.setState({ active });
    }
  };
  return {
    run,
    cancel: () => cancelRun(current),
    running: !!active,
    stopping: !!active?.stopping,
    elapsedMs: active?.elapsedMs ?? null,
    percent: jobPercent(active),
  };
}

// A fresh manual click can replace the clipboard. A background completion
// may do so only if nothing has changed since that click.
export async function copyPreparedFile(file: PreparedFile, revision?: number | null) {
  if (file.temporary || !file.path) throw new Error('Save the rendered preview before copying.');
  if (revision !== undefined) {
    if (revision === null || revision !== (await api.clipboardRevision().catch(() => null)))
      return false;
  }
  if (file.stamp) await api.copyFileToClipboard(file.path, revision, file.stamp);
  else await api.copyFileToClipboard(file.path, revision);
  return true;
}
