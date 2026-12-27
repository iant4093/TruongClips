import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { afterEach, expect, it } from 'vitest';
import { ClipToastApp } from '../src/toast/ClipToastApp';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(resetTauriMock);

const clip = {
  id: 'gameplay',
  game_name: 'Slalom',
  title: 'Finish',
  duration_ms: 10_000,
  health_json: '{}',
  is_favorite: false,
};

it('shows the trigger before file actions, then opens the recovered clip without a stale notice', async () => {
  const calls = mockCommands({
    get_latest_toast_clip: () => ({ clip: null, notice: 'Saving clip…', duration_secs: 6 }),
    set_toast_paused: () => null,
    clip_thumbnail: () => null,
    open_clip_from_toast: () => null,
  });
  render(<ClipToastApp />);
  expect(await screen.findByText('Saving clip…')).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Edit' })).toBeNull();
  expect(calls.some(([cmd]) => cmd === 'clip_thumbnail')).toBe(false);
  await act(() =>
    emit('clip-toast-payload', { clip, notice: 'Partial recording saved', duration_secs: 6 }),
  );
  expect(screen.getByText('Partial recording saved')).toBeInTheDocument();
  expect(screen.queryByText('Saving clip…')).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
  expect(calls).toContainEqual(['open_clip_from_toast', { clipId: 'gameplay' }]);
  expect(screen.queryByText('Partial recording saved')).toBeNull();
});

it('does not let a slow initial payload hide a completion that arrived first', async () => {
  let resolve!: (value: unknown) => void;
  const pending = new Promise((done) => {
    resolve = done;
  });
  const calls = mockCommands({
    get_latest_toast_clip: () => pending,
    set_toast_paused: () => null,
    clip_thumbnail: () => null,
  });
  render(<ClipToastApp />);
  await waitFor(() => expect(calls.some(([cmd]) => cmd === 'get_latest_toast_clip')).toBe(true));
  await act(() => emit('clip-toast-payload', { clip, notice: 'Clip saved', duration_secs: 6 }));
  await act(async () => {
    resolve({ clip: null, notice: 'Saving clip…', duration_secs: 6 });
    await pending;
  });
  expect(screen.getByText('Clip saved')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Edit' })).toBeEnabled();
});
