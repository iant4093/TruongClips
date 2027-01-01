import { StrictMode } from 'react';
import { ClipVideo } from '../src/components/ClipVideo';
import { mockConvertFileSrc } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { TrashView } from '../src/components/TrashView';
import { LibraryView } from '../src/components/LibraryView';
import { missingFiles, queueThumbnail } from '../src/lib/libraryQueue';
import * as api from '../src/lib/tauri';
import { useStudioStore } from '../src/store/useStudioStore';
import type { ClipRecord } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

function library(count: number): ClipRecord[] {
  return Array.from({ length: count }, (_, index) => ({
    id: 'card-' + index,
    game_name: 'Game',
    title: 'Match ' + index,
    file_path: 'D:/Videos/Match ' + index + '.mp4',
    drive_uuid: null,
    session_id: null,
    created_at: 1800000000 - Math.floor(index / 10),
    duration_ms: 61000,
    width: 2560,
    height: 1440,
    fps: 60,
    codec: 'h264',
    is_hdr: false,
    file_size_bytes: 840000000,
    cover_frame_ms: null,
    tracks_json: '[]',
    health_json: '{}',
    watched_at: null,
    is_favorite: false,
    deleted_at: null,
  }));
}
const store = useStudioStore;
const noMissing = { missing_count: 0, missing_clip_ids: [], sample_paths: [] };

beforeEach(() => {
  localStorage.clear();
  mockConvertFileSrc('windows');
  store.setState({ pushToast: vi.fn() });
});
afterEach(async () => {
  await resetTauriMock();
  vi.restoreAllMocks();
  store.setState(store.getInitialState(), true);
});

it('shows the specific save problem on the right card and keeps healthy cards clear', async () => {
  const warnings = [
    { reason: 'missing_end', ms: 3450 },
    { reason: 'timing_unknown' },
    { reason: 'privacy' },
    { reason: 'display_changed' },
    { reason: 'low_disk' },
    { reason: 'worker_exited' },
  ];
  const clips = library(warnings.length + 1);
  warnings.forEach((warning, i) => {
    clips[i].health_json = JSON.stringify({ save_warning: warning, duplicated_frames: 4 });
  });
  const calls = mockCommands({ clip_thumbnail: () => null, check_missing_clips: () => noMissing });
  store.setState({ clips });
  const { container } = render(<LibraryView />);
  await waitFor(() =>
    expect(calls.filter(([cmd]) => cmd === 'clip_thumbnail')).toHaveLength(clips.length),
  );
  expect(
    Array.from(
      container.querySelectorAll('.selectable-card'),
      (card) => card.querySelector('.badge-warn')?.textContent,
    ),
  ).toEqual([
    'Last 3.5s missing',
    'Check the end of this clip',
    'Stopped for privacy',
    'Stopped · display changed',
    'Stopped · low disk space',
    'Recording ended early',
    undefined,
  ]);
});

it('loads 5,000 records in cursor order and favorites without reloading any lists', async () => {
  const rows = library(5000);
  const calls = mockCommands({
    list_clips: ({ before, pageSize }) => {
      const index = before
        ? rows.findIndex((c) => c.id === (before as [number, string])[1]) + 1
        : 0;
      if (index) expect(before).toEqual([rows[index - 1].created_at, rows[index - 1].id]);
      expect(pageSize).toEqual(256);
      return rows.slice(index, index + Number(pageSize));
    },
    clip_thumbnail: () => null,
    toggle_favorite: () => true,
    check_missing_clips: () => noMissing,
  });
  const clips = await api.listClips();
  expect(clips.map((c) => c.id)).toEqual(rows.map((c) => c.id));
  expect(calls.filter(([cmd]) => cmd === 'list_clips')).toHaveLength(20);
  store.setState({ clips });
  const { container } = render(<LibraryView />);
  await waitFor(() => expect(calls.filter(([cmd]) => cmd === 'clip_thumbnail')).toHaveLength(18));
  expect(container.querySelectorAll('.selectable-card')).toHaveLength(18);
  const fav = screen.getAllByRole('button', { name: 'Favorite clip' })[0];
  calls.length = 0;
  fireEvent.click(fav);
  await waitFor(() => expect(fav).toHaveAttribute('aria-pressed', 'true'));
  expect(calls).toEqual([['toggle_favorite', { clipId: clips[0].id }]]);
  expect(store.getState().clips[1]).toBe(clips[1]);
  fireEvent.click(screen.getByRole('button', { name: /Show more/ }));
  expect(container.querySelectorAll('.selectable-card')).toHaveLength(36);
});

it('stops obsolete page reads and keeps local moves when a stale snapshot completes', async () => {
  const rows = library(300);
  let current = true;
  const calls = mockCommands({
    list_clips: ({ before }) => {
      current = false;
      return before ? rows.slice(256) : rows.slice(0, 256);
    },
    list_trashed_clips: () => [],
    list_collections: () => [],
    list_tags: () => [],
    list_export_jobs: () => [],
    storage_breakdown: () => [],
  });
  await api.listClips(false, () => current);
  expect(calls).toHaveLength(1);
  store.setState({ clips: rows });
  const refreshing = store.getState().refreshLibrary();
  store.getState().removeClipsLocally([rows[2].id]);
  store.setState((s) => ({
    clips: s.clips.map((c, i) =>
      i ? c : { ...c, is_favorite: true, title: 'Edited during refresh' },
    ),
  }));
  await refreshing;
  expect(store.getState().clips[0]).toMatchObject({
    is_favorite: true,
    title: 'Edited during refresh',
  });
  expect(store.getState().clips).toHaveLength(299);
  expect(store.getState().trashedClips.map((c) => c.id)).toEqual([rows[2].id]);
  await store.getState().refreshExports();
  expect(calls.some(([cmd]) => ['list_export_jobs', 'storage_breakdown'].includes(cmd))).toBe(
    false,
  );
  store.setState({ activeView: 'exports' });
  await store.getState().refreshExports();
  expect(calls.slice(-2).map(([cmd]) => cmd)).toEqual(['list_export_jobs', 'storage_breakdown']);
});

it('counts only confirmed moves and retries only the failed selection', async () => {
  const clips = library(2);
  store.setState({ clips });
  let attempt = 0;
  const calls = mockCommands({
    clip_thumbnail: () => null,
    trash_clips: () => [clips[attempt++].id],
  });
  render(<LibraryView />);
  fireEvent.click(screen.getByRole('button', { name: 'Select' }));
  for (const row of clips) fireEvent.click(screen.getByLabelText('Select ' + row.title));
  fireEvent.click(screen.getByRole('button', { name: 'Delete (2)' }));
  const retry = await screen.findByRole('button', { name: 'Retry failed' });
  expect(store.getState().pushToast).toHaveBeenCalledWith(
    'error',
    'Moved 1 of 2 clips. 1 still selected.',
  );
  expect(screen.getByLabelText('Select Match 1')).toBeChecked();
  fireEvent.click(retry);
  await waitFor(() => expect(store.getState().clips).toHaveLength(0));
  expect(calls.filter(([cmd]) => cmd === 'trash_clips').map(([, args]) => args)).toEqual([
    { ids: ['card-0', 'card-1'] },
    { ids: ['card-1'] },
  ]);
  expect(store.getState().trashedClips).toHaveLength(2);
});

it('releases buffered video on unmount while leaving Strict Mode and active playback alone', async () => {
  const pause = vi.spyOn(HTMLMediaElement.prototype, 'pause').mockImplementation(() => {});
  const load = vi.spyOn(HTMLMediaElement.prototype, 'load').mockImplementation(() => {});
  const view = render(
    <StrictMode>
      <ClipVideo src="tcmedia://localhost/sample" />
    </StrictMode>,
  );
  const video = view.container.querySelector('video')!;
  Object.defineProperties(video, { networkState: { value: 2 }, paused: { value: false } });
  await Promise.resolve();
  expect(video).toHaveAttribute('src');
  expect(load).not.toHaveBeenCalled();
  view.unmount();
  await Promise.resolve();
  expect(pause).toHaveBeenCalledOnce();
  expect(load).toHaveBeenCalledOnce();
  expect(video).not.toHaveAttribute('src');
});

it('shares disk checks and skips abandoned thumbnail requests even before IPC', async () => {
  const final = vi.fn();
  const finishes: Array<() => void> = [];
  const calls = mockCommands({
    clip_thumbnail: () => new Promise((resolve) => finishes.push(() => resolve('thumb'))),
    check_missing_clips: () => noMissing,
  });
  const cancel = library(20).map((c) => queueThumbnail(c.id, final));
  await waitFor(() => expect(finishes).toHaveLength(2));
  cancel.forEach((stop) => stop());
  finishes.forEach((f) => f());
  await Promise.all([missingFiles('library-a'), missingFiles('library-a')]);
  await missingFiles('library-a');
  await missingFiles('library-b');
  expect(calls.filter(([cmd]) => cmd === 'clip_thumbnail')).toHaveLength(2);
  expect(final).not.toHaveBeenCalled();
  expect(calls.filter(([cmd]) => cmd === 'check_missing_clips')).toHaveLength(2);
});

it('does not report a restore if the clip disappeared from Recently Deleted', async () => {
  mockCommands({ restore_clip: () => false });
  const refreshLibrary = vi.fn(async () => {});
  store.setState({ trashedClips: [{ ...library(1)[0], deleted_at: 100 }], refreshLibrary });
  render(<TrashView />);
  fireEvent.click(screen.getByRole('button', { name: 'Restore' }));
  await waitFor(() => expect(refreshLibrary).toHaveBeenCalledTimes(1));
  expect(store.getState().pushToast).toHaveBeenCalledWith(
    'info',
    expect.stringContaining('no longer'),
  );
  expect(store.getState().pushToast).not.toHaveBeenCalledWith('success', expect.anything());
});
