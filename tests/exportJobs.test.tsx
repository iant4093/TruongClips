import { act, fireEvent, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { ExportsAndStorageView } from '../src/components/ExportsAndStorageView';
import { defaultEdit } from '../src/lib/clipEdit';
import { discardDraft, stageDraft } from '../src/lib/editDrafts';
import * as api from '../src/lib/tauri';
import { useClipExport, useExportJobs } from '../src/lib/useClipExport';
import { useStudioStore } from '../src/store/useStudioStore';
import type { ExportJobRecord } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

const job: ExportJobRecord = {
  id: 'queued-1',
  clip_id: 'original-clip',
  output_path: 'D:/Exports/first.mp4',
  status: 'queued',
  preset: 'original_quality',
  progress_pct: 0,
  error_message: null,
  created_at: 100,
  updated_at: 100,
};
const edit = { ...defaultEdit(60000, []), trim_start_ms: 340, trim_end_ms: 2340 };
const request = {
  clipId: job.clip_id,
  preset: 'original_quality' as const,
  edit,
  durationMs: 2000,
  sourceRevision: 'file-v1',
};
const pushToast = vi.fn();

beforeEach(() => {
  pushToast.mockClear();
  mockCommands({
    share_preview_usage: () => ({ bytes: 0, unused: 0 }),
    list_cleanup_candidates: () => [],
    storage_breakdown: () => [],
    list_export_jobs: () => [job],
  });
  useStudioStore.setState({ activeView: 'exports', storage: [], exportJobs: [job], pushToast });
});

afterEach(async () => {
  await resetTauriMock();
  vi.restoreAllMocks();
  useExportJobs.setState(useExportJobs.getInitialState(), true);
  useStudioStore.setState(useStudioStore.getInitialState(), true);
  discardDraft(job.clip_id, 'file-v1');
});

it('keeps one live progress and cancel control after leaving the editor and allows retry', async () => {
  let fail!: (error: string) => void;
  let report!: (update: number | ExportJobRecord) => void;
  const send = vi
    .spyOn(api, 'enqueueAndRunExport')
    .mockImplementationOnce((_id, _clip, _preset, _path, _edit, update) => {
      report = update!;
      report(job);
      return new Promise((_, reject) => {
        fail = reject;
      });
    });
  const cancel = vi
    .spyOn(api, 'cancelExport')
    .mockResolvedValueOnce(false)
    .mockResolvedValueOnce(true);
  const hook = renderHook(useClipExport);
  let complete!: Promise<unknown>;
  act(() => {
    complete = hook.result.current
      .run(job.clip_id, 'original_quality', job.output_path, edit, {
        durationMs: 2000,
        sourceRevision: 'file-v1',
      })
      .catch((e) => e);
  });
  const id = send.mock.calls[0][0];
  hook.unmount();
  render(<ExportsAndStorageView />);
  await screen.findByRole('button', { name: 'Cancel' });
  act(() => report(970));
  expect(screen.getByRole('progressbar')).toHaveValue(48);
  expect(screen.getByText('Exporting')).toBeVisible();
  expect(screen.getAllByText('first.mp4')).toHaveLength(1);
  act(() => report(2100));
  expect(screen.getByRole('progressbar')).toHaveValue(99);
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  await waitFor(() => expect(screen.getByRole('button', { name: 'Cancel' })).toBeEnabled());
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(cancel.mock.calls).toEqual([[id], [id]]);
  expect(screen.getByRole('button', { name: 'Canceling…' })).toBeDisabled();
  await act(async () => {
    fail('Canceled.');
    expect(await complete).toBe('Canceled.');
    useStudioStore.setState({ exportJobs: [{ ...job, status: 'cancelled' }] });
  });
  expect(useExportJobs.getState().active).toEqual({});
  expect(useExportJobs.getState().retries[job.id]).toEqual(request);
  const pick = vi.spyOn(api, 'pickSavePath').mockResolvedValue('E:/second.mp4');
  send.mockResolvedValueOnce({
    ...job,
    id: 'second',
    status: 'completed',
    output_path: 'E:/second.mp4',
  });
  vi.spyOn(api, 'listExportJobs').mockResolvedValue([
    { ...job, id: 'second', status: 'completed', output_path: 'E:/second.mp4' },
  ]);
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
  await screen.findByRole('button', { name: 'Show file' });
  expect(pick).toHaveBeenCalledTimes(1);
  expect(send).toHaveBeenLastCalledWith(
    expect.any(String),
    job.clip_id,
    request.preset,
    'E:/second.mp4',
    edit,
    expect.any(Function),
    { sourceRevision: 'file-v1' },
  );
  const reveal = vi.spyOn(api, 'revealInFolder').mockResolvedValue(undefined);
  fireEvent.click(screen.getByRole('button', { name: 'Show file' }));
  expect(reveal).toHaveBeenCalledWith('E:/second.mp4');
});

it('guards unsaved drafts and never rebuilds burned captions from unrelated session state', async () => {
  const failed = { ...job, status: 'failed' };
  vi.spyOn(api, 'listExportJobs').mockResolvedValue([failed]);
  const pick = vi.spyOn(api, 'pickSavePath').mockResolvedValue(null);
  stageDraft({ id: job.clip_id, revision: request.sourceRevision, edit });
  useExportJobs.setState({ retries: { [job.id]: request } });
  render(<ExportsAndStorageView />);
  fireEvent.click(await screen.findByRole('button', { name: 'Retry' }));
  await waitFor(() =>
    expect(pushToast).toHaveBeenCalledWith('error', expect.stringContaining('unsaved changes')),
  );
  expect(pick).not.toHaveBeenCalled();
  act(() =>
    useExportJobs.setState({
      retries: { [job.id]: { ...request, edit: { ...edit, burn_captions: true } } },
    }),
  );
  expect(screen.getByRole('button', { name: 'Open editor' })).toBeEnabled();
  expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
});
