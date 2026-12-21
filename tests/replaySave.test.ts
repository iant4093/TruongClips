import { afterEach, expect, it, vi } from 'vitest';
import { useStudioStore } from '../src/store/useStudioStore';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(async () => {
  useStudioStore.setState(useStudioStore.getInitialState(), true);
  await resetTauriMock();
});

it('keeps polling status without loading the library during a fullscreen save', async () => {
  let saved = 0;
  let playing = true;
  mockCommands({
    get_daemon_status: () => ({
      connected: true,
      status: { clips_saved: saved, game_in_foreground: playing },
    }),
  });
  const refreshLibrary = vi.fn().mockResolvedValue(undefined);
  const pushToast = vi.fn();
  useStudioStore.setState({ refreshLibrary, pushToast });
  const { refreshDaemon } = useStudioStore.getState();
  await refreshDaemon();
  saved++;
  await refreshDaemon();
  expect(useStudioStore.getState().daemonStatus?.clips_saved).toBe(1);
  expect(refreshLibrary).not.toHaveBeenCalled();
  expect(pushToast).not.toHaveBeenCalled();

  playing = false;
  saved++;
  await refreshDaemon();
  expect(refreshLibrary).toHaveBeenCalledOnce();
  expect(pushToast).toHaveBeenCalledOnce();
});
