import { afterEach, expect, it, vi } from 'vitest';
import { useStudioStore } from '../src/store/useStudioStore';
import type { AppConfig } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(async () => {
  useStudioStore.setState(useStudioStore.getInitialState(), true);
  await resetTauriMock();
});

it('reports an interrupted recording once and keeps the library deferred in a game', async () => {
  let interrupted = false;
  mockCommands({
    get_daemon_status: () => ({
      connected: true,
      status: {
        clips_saved: interrupted ? 1 : 0,
        game_in_foreground: true,
        health: { recording_interrupted: interrupted },
      },
    }),
  });
  const refreshLibrary = vi.fn().mockResolvedValue(undefined);
  const pushToast = vi.fn();
  useStudioStore.setState({ refreshLibrary, pushToast });
  const { refreshDaemon } = useStudioStore.getState();
  await refreshDaemon();
  interrupted = true;
  await refreshDaemon();
  await refreshDaemon();
  expect(pushToast).toHaveBeenCalledExactlyOnceWith(
    'error',
    expect.stringContaining('stopped early'),
  );
  expect(refreshLibrary).not.toHaveBeenCalled();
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

it('refreshes without repeating the tray confirmation when the editor wakes', async () => {
  let saved = 0;
  mockCommands({
    get_daemon_status: () => ({
      connected: true,
      status: { clips_saved: saved, game_in_foreground: false },
    }),
  });
  const refreshLibrary = vi.fn().mockResolvedValue(undefined);
  const pushToast = vi.fn();
  useStudioStore.setState({
    config: { daemon: { borderless_toast_enabled: true } } as AppConfig,
    refreshLibrary,
    pushToast,
  });
  const { refreshDaemon } = useStudioStore.getState();
  await refreshDaemon();
  saved++;
  await refreshDaemon();
  expect(refreshLibrary).toHaveBeenCalledOnce();
  expect(pushToast).not.toHaveBeenCalled();
});

it.each([
  [false, 'Saved · last 1.5s missing'],
  [true, 'Saved early · low disk space'],
] as const)(
  'reports the specific interruption only once (recording %s)',
  async (session, detail) => {
    let saved = 0;
    mockCommands({
      get_daemon_status: () => ({
        connected: true,
        status: {
          clips_saved: saved,
          game_in_foreground: false,
          health: { recording_interrupted: session && !!saved },
          saves: saved ? [{ id: 'a', session, phase: 'ready', detail }] : [],
        },
      }),
    });
    const pushToast = vi.fn();
    useStudioStore.setState({ refreshLibrary: vi.fn().mockResolvedValue(undefined), pushToast });
    const { refreshDaemon } = useStudioStore.getState();
    await refreshDaemon();
    saved++;
    await refreshDaemon();
    await refreshDaemon();
    expect(pushToast).toHaveBeenCalledExactlyOnceWith('info', detail);
  },
);
