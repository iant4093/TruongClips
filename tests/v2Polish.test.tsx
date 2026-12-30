import { mockConvertFileSrc } from '@tauri-apps/api/mocks';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { EditorView } from '../src/components/EditorView';
import { LiveBufferView } from '../src/components/LiveBufferView';
import { SettingsView } from '../src/components/SettingsView';
import * as timeline from '../src/components/TimelineEditor';
import * as api from '../src/lib/tauri';
import { useStudioStore } from '../src/store/useStudioStore';
import {
  sourcePreview,
  hasExcludedSpeech,
  discordSize,
  rememberDiscordSize,
} from '../src/lib/shareOptions';
import { defaultEdit } from '../src/lib/clipEdit';
import type {
  AppConfig,
  ClipTrackMeta,
  ClipRecord,
  DaemonStatus,
  WhisperModelSpec,
} from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

const tracks = ['mix', 'game', 'mic', 'voice', 'system_other'].map((role, index) => ({
  index,
  role,
  label: ['Mix', 'Game', 'Microphone', 'Voice chat', 'Other'][index],
})) as ClipTrackMeta[];
const config = {
  audio: { voice_apps: ['Discord'] },
  buffer: { duration_secs: 60, low_disk_threshold_gb: 5 },
  daemon: {},
  recording: { fps: 60, hdr_auto_tonemap: true, width: 2560, height: 1440, cqp: 16 },
  ai: { whisper_model: 'small.en', wake_word_phrase: 'Clip that', wake_word_enabled: true },
  hotkeys: {
    save_replay: 'Alt+F10',
    toggle_recording: 'Alt+F9',
    drop_bookmark: 'Alt+F8',
    toggle_privacy_mode: 'Alt+M',
  },
  facecam: { device: { id: 'usb', name: 'USB' }, recording: false, replay: false },
  export: { discord_default_target_mb: 25 },
} as AppConfig;
const clip = {
  id: 'one',
  file_path: 'gameplay.mp4',
  game_name: 'Game',
  duration_ms: 12000,
  width: 1920,
  height: 1080,
  file_size_bytes: 5000,
  fps: 60,
  codec: 'h264',
  health_json: '{}',
  tracks_json: JSON.stringify(tracks),
} as ClipRecord;
const status = {
  state: 'recording_session',
  replay_enabled: true,
  capture_target: { kind: 'active_game_or_display' },
  facecam: { state: 'live', replay: true, recording: true, input_fps: 30, spool_bytes: 4096 },
  buffer: { buffered_secs: 35, target_secs: 60, disk_bytes: 200000 },
  health: { avg_fps: 58.9, fps_measured: true, recording_fps: 59.7, active_encoder: 'nvenc' },
  gpu: { adapter_name: 'GPU' },
  shortcut_states: { 'Alt+F10': 'fallback', 'Alt+M': 'registered' },
} as unknown as DaemonStatus;
beforeEach(() => {
  localStorage.clear();
  mockConvertFileSrc('windows');
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null);
  useStudioStore.setState({
    daemonConnected: true,
    config,
    daemonStatus: status,
    selectedClipId: 'one',
    clips: [clip],
    whisperModels: [
      { id: 'small.en', label: 'Whisper', size_mb: 480, installed: true },
      { id: 'parakeet-tdt-0.6b-v3', label: 'Parakeet', size_mb: 465, installed: true },
    ] as WhisperModelSpec[],
    refreshDaemon: vi.fn().mockResolvedValue(undefined),
    pushToast: vi.fn(),
  });
});
afterEach(async () => {
  await resetTauriMock();
  vi.restoreAllMocks();
  useStudioStore.setState(useStudioStore.getInitialState(), true);
});

const button = (name: string | RegExp) => screen.getByRole('button', { name });
const line = (text: string) => ({ id: 42, start_ms: 500, end_ms: 1500, text });
function editor(generate: (payload: Record<string, unknown>) => unknown, read?: () => unknown) {
  let saved = [line('Corrected')];
  const calls = mockCommands({
    get_clip_edit: () => null,
    list_bookmarks: () => [],
    list_custom_caption_fonts: () => [],
    clip_thumbnail: () => null,
    get_transcript: read ?? (() => ({ segments_json: JSON.stringify(saved) })),
    generate_captions: generate,
    save_transcript: ({ segments }) => {
      saved = segments as typeof saved;
      return null;
    },
    save_clip_edit: ({ segments }) => {
      if (segments) saved = segments as typeof saved;
      return null;
    },
    set_auto_update_busy: () => null,
    set_caption_model: () => null,
    cancel_captions: () => true,
  });
  const view = render(<EditorView />);
  return { calls, view, transcript: () => saved };
}

it('blocks export and Discord copy when the quick cut removes the whole clip', async () => {
  useStudioStore.setState({ clips: [{ ...clip, duration_ms: 2000 }] });
  vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  editor(() => []);
  await screen.findByDisplayValue('Corrected');
  const out = button('Export Clip');
  expect(out).toBeEnabled();
  fireEvent.click(button('Cut 2.5s'));
  expect(await screen.findByText(/Leave at least 0.2 seconds/)).toBeInTheDocument();
  expect(out).toBeDisabled();
  expect(button('Copy for Discord')).toBeDisabled();
});

it('paints partial and complete waveform bars without starting a gradient during playback', async () => {
  const fillRect = vi.fn();
  const createLinearGradient = vi.fn(() => ({ addColorStop: vi.fn() }));
  const context = {
    setTransform: vi.fn(),
    clearRect: vi.fn(),
    beginPath: vi.fn(),
    moveTo: vi.fn(),
    lineTo: vi.fn(),
    stroke: vi.fn(),
    createLinearGradient,
    fillRect,
  };
  vi.mocked(HTMLCanvasElement.prototype.getContext).mockReturnValue(
    context as unknown as CanvasRenderingContext2D,
  );
  const prepare = vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  editor(() => []);
  await waitFor(() => expect(prepare).toHaveBeenCalledOnce());
  const publish = prepare.mock.calls[0][1];
  act(() => publish([1, -1]));
  const firstPass = fillRect.mock.calls.length;
  expect(firstPass).toBeGreaterThan(0);
  fillRect.mockClear();
  act(() => publish([1, 0.5]));
  expect(fillRect.mock.calls.length).toBeGreaterThan(firstPass);
  expect(createLinearGradient).not.toHaveBeenCalled();
});

it('shows the first bars before the mixer finishes and ignores a previous clip arriving late', async () => {
  const paint = vi
    .spyOn(timeline, 'TimelineEditor')
    .mockImplementation(({ waveform }) => <output data-testid="bars">{waveform.join(',')}</output>);
  const cancel = vi.spyOn(api, 'cancelAudioPreview').mockResolvedValue(true);
  const streams = new Map<string, (peaks: number[]) => void>();
  const pending: Array<() => void> = [];
  const prepare = vi.spyOn(api, 'prepareAudioPreviewTracks').mockImplementation(
    (id, publish) =>
      new Promise((resolve) => {
        streams.set(id, publish);
        pending.push(() => resolve([]));
      }),
  );
  editor(() => []);
  await waitFor(() => expect(streams.has('one')).toBe(true));
  act(() => streams.get('one')!([0.5, -1]));
  expect(await screen.findByTestId('bars')).toHaveTextContent('0.5,-1');
  act(() =>
    useStudioStore.setState({
      selectedClipId: 'two',
      clips: [clip, { ...clip, id: 'two', file_path: 'second.mp4' }],
    }),
  );
  await waitFor(() => expect(streams.has('two')).toBe(true));
  await act(async () => {
    streams.get('two')!([0.25, 1]);
    streams.get('one')!([0, 0]);
    pending.reverse().forEach((finish) => finish());
  });
  expect(screen.getByTestId('bars')).toHaveTextContent('0.25,1');
  expect(prepare).toHaveBeenCalledTimes(2);
  expect(cancel).toHaveBeenCalledExactlyOnceWith(prepare.mock.calls[0][2]);
  expect(prepare.mock.calls[0][2]).not.toEqual(prepare.mock.calls[1][2]);
  paint.mockRestore();
});

it.each([false, true])(
  'retries an unknown track list and respects a prior edit (%s)',
  async (hasEdit) => {
    useStudioStore.setState({ clips: [{ ...clip, duration_ms: 0, tracks_json: '[]' }] });
    const prepare = vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
    if (hasEdit) {
      vi.spyOn(api, 'getClipEdit').mockResolvedValue({
        track_settings_json: JSON.stringify({ tracks: [{ track_index: 0, muted: true }] }),
        middle_cuts_json: '[]',
        crop_json: '{}',
        trim_start_ms: 0,
        trim_end_ms: null,
        clip_id: clip.id,
      } as NonNullable<Awaited<ReturnType<typeof api.getClipEdit>>>);
    }
    const { view } = editor(() => []);
    if (hasEdit) {
      await screen.findByText('Couldn’t load your edits');
      expect(view.container.querySelector('video')).toBeNull();
    } else {
      await screen.findByDisplayValue('Corrected');
      expect(view.container.querySelector('video')!.muted).toBe(false);
    }
    expect(prepare).toHaveBeenCalledOnce();
  },
);

it('blocks playback and saves on a failed edit read and lets the user retry', async () => {
  const read = vi
    .spyOn(api, 'getClipEdit')
    .mockRejectedValueOnce(new Error('locked'))
    .mockResolvedValue(null);
  vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  const { view, calls } = editor(() => []);
  await screen.findByText('Couldn’t load your edits');
  expect(view.container.querySelector('video')).toBeNull();
  expect(calls.some(([method]) => method === 'save_clip_edit')).toBe(false);
  fireEvent.click(button('Retry'));
  await screen.findByDisplayValue('Corrected');
  expect(view.container.querySelector('video')!.muted).toBe(false);
  expect(read).toHaveBeenCalledTimes(2);
});

it.each([0, 160])(
  'only requests a single-track mixer for advanced audio changes (%i ms)',
  async (sync_offset_ms) => {
    useStudioStore.setState({ clips: [{ ...clip, tracks_json: JSON.stringify([tracks[0]]) }] });
    const prepare = vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
    vi.spyOn(api, 'getClipEdit').mockResolvedValue({
      track_settings_json: JSON.stringify({
        tracks: [{ track_index: 0, muted: false, sync_offset_ms }],
      }),
      middle_cuts_json: '[]',
      crop_json: '{}',
      trim_start_ms: 0,
      trim_end_ms: null,
      clip_id: clip.id,
    } as NonNullable<Awaited<ReturnType<typeof api.getClipEdit>>>);
    const { view } = editor(() => []);
    await screen.findByDisplayValue('Corrected');
    await waitFor(() => expect(prepare).toHaveBeenCalledOnce());
    expect(prepare.mock.calls[0][3]).toBe(!!sync_offset_ms);
    expect(view.container.querySelector('video')!.muted).toBe(!!sync_offset_ms);
  },
);

it.each([true, false])(
  'preserves play intent across the one automatic decode retry (%s)',
  async (playing) => {
    vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
    const play = vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue(undefined);
    const { view } = editor(() => []);
    await screen.findByDisplayValue('Corrected');
    const first = view.container.querySelector('video')!;
    first.currentTime = 3.25;
    if (playing) fireEvent.play(first);
    Object.defineProperty(first, 'error', { value: { code: 3 } });
    fireEvent.error(first);
    const retry = view.container.querySelector('video')!;
    Object.defineProperty(retry, 'duration', { value: 12 });
    fireEvent.loadedMetadata(retry);
    expect(retry.currentTime).toBe(3.25);
    expect(play).toHaveBeenCalledTimes(playing ? 1 : 0);
  },
);

it('keeps the updater paused through an editor write failure and clears it on retry or undo', async () => {
  vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  vi.spyOn(api, 'saveTranscript').mockRejectedValueOnce(new Error('busy'));
  const { calls, transcript } = editor(() => []);
  const field = await screen.findByDisplayValue('Corrected');
  const hint = () => calls.filter(([cmd]) => cmd === 'set_auto_update_busy').at(-1)?.[1];
  const change = (value: string) => fireEvent.change(field, { target: { value } });
  change('Reversible');
  await waitFor(() => expect(hint()).toEqual({ reason: 'Edits are being saved' }));
  change('Corrected');
  await waitFor(() => expect(hint()).toEqual({ reason: null }));
  change('Retry me');
  await waitFor(() => expect(hint()).toEqual({ reason: 'The editor has unsaved changes' }), {
    timeout: 3000,
  });
  fireEvent.click(button('Retry Save'));
  await waitFor(() => expect(transcript()[0].text).toBe('Retry me'));
  await waitFor(() => expect(hint()).toEqual({ reason: null }));
});

it('prevents manual installation while settings are dirty and clears its hint when leaving', async () => {
  const calls = mockCommands({
    check_update_feed: () => ({ available: true, version: '2.1.1000', notes: null }),
    set_auto_update_busy: () => null,
    install_native_update: () => null,
  });
  const view = render(<SettingsView />);
  const hint = () => calls.filter(([cmd]) => cmd === 'set_auto_update_busy').at(-1)?.[1];
  const edit = () => {
    fireEvent.click(button('Audio & camera'));
    fireEvent.change(screen.getByLabelText('Voice chat apps (separate track)'), {
      target: { value: 'Discord, TeamSpeak' },
    });
  };
  edit();
  await waitFor(() => expect(hint()).toEqual({ reason: 'You have unsaved settings' }));
  fireEvent.click(button('App'));
  fireEvent.click(button('Check for Updates'));
  const install = await screen.findByRole('button', { name: 'Download & Install Update' });
  expect(install).toBeDisabled();
  fireEvent.click(install);
  expect(calls.some(([cmd]) => cmd === 'install_native_update')).toBe(false);
  fireEvent.click(button('Revert'));
  await waitFor(() => expect(hint()).toEqual({ reason: null }));
  expect(install).toBeEnabled();
  edit();
  await waitFor(() => expect(hint()).toEqual({ reason: 'You have unsaved settings' }));
  view.unmount();
  await waitFor(() => expect(hint()).toEqual({ reason: null }));
});

it('uses the original mix without extra decoders, posters or losing edits on playback retry', async () => {
  const newAudio = vi.spyOn(window, 'Audio');
  const prepare = vi
    .spyOn(api, 'prepareAudioPreviewTracks')
    .mockResolvedValue(
      tracks.slice(1).map(({ index }) => ({ track_index: index, file_path: index + '.m4a' })),
    );
  const { calls, view, transcript } = editor(() => []);
  const text = await screen.findByDisplayValue('Corrected');
  const video = () => view.container.querySelector('video')!;
  const first = video();
  expect(first).not.toHaveAttribute('poster');
  expect(first.style.opacity).toBe('');
  expect(first.muted).toBe(false);
  expect(newAudio).not.toHaveBeenCalled();
  expect(calls.some(([name]) => name === 'clip_thumbnail')).toBe(false);
  fireEvent.change(text, { target: { value: 'Unflushed edit' } });
  const fail = () => {
    Object.defineProperty(video(), 'error', { value: { code: 3 } });
    fireEvent.error(video());
  };
  fail();
  expect(video()).not.toBe(first);
  fail();
  fireEvent.click(button('Retry Playback'));
  expect(screen.getByDisplayValue('Unflushed edit')).toBeInTheDocument();
  await waitFor(() => expect(transcript()[0].text).toBe('Unflushed edit'), { timeout: 3000 });
  expect(prepare).toHaveBeenCalledOnce();
  expect(calls.filter(([name]) => name === 'get_clip_edit')).toHaveLength(1);
  expect(newAudio).not.toHaveBeenCalled();
});

it('waits for the replacement player to settle after a failed seek', async () => {
  vi.spyOn(api, 'openClipMedia').mockResolvedValueOnce({
    token: 'video',
    revision: 'original',
    stream: 'http://127.0.0.1:12345/video',
    compact_audio: false,
  });
  const prepare = vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  const { view } = editor(() => []);
  await screen.findByDisplayValue('Corrected');
  const first = view.container.querySelector('video')!;
  vi.useFakeTimers();
  try {
    Object.defineProperty(first, 'seeking', { value: true });
    fireEvent.seeking(first);
    fireEvent.error(first);
    const replacement = view.container.querySelector('video')!;
    expect(replacement).not.toBe(first);
    fireEvent.waiting(replacement);
    await act(() => vi.advanceTimersByTimeAsync(1500));
    expect(prepare).not.toHaveBeenCalled();
    fireEvent.canPlay(replacement);
    await act(() => vi.advanceTimersByTimeAsync(1200));
    expect(prepare).toHaveBeenCalledOnce();
    fireEvent.canPlay(replacement);
    await act(() => vi.advanceTimersByTimeAsync(1600));
    expect(prepare).toHaveBeenCalledOnce();
  } finally {
    vi.useRealTimers();
  }
});

it('finishes a drag on the replacement player even if release comes before metadata', async () => {
  vi.spyOn(api, 'prepareAudioPreviewTracks').mockResolvedValue([]);
  const { view } = editor(() => []);
  await screen.findByDisplayValue('Corrected');
  const first = view.container.querySelector('video')!;
  const track = view.container.querySelector<HTMLElement>('.timeline-track')!;
  const canvas = view.container.querySelector<HTMLElement>('.timeline-canvas')!;
  vi.spyOn(canvas, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 1200, 60));
  track.setPointerCapture = vi.fn();
  Object.defineProperties(first, {
    paused: { value: false },
    error: { value: { code: 3 } },
  });
  first.currentTime = 2;
  vi.spyOn(first, 'pause').mockImplementation(() => {});
  const play = vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue(undefined);
  const pointer = (name: string, clientX: number) =>
    Object.assign(new MouseEvent(name, { bubbles: true, clientX, button: 0 }), { pointerId: 4 });
  fireEvent(track, pointer('pointerdown', 400));
  expect(first.dataset.scrubbing).toBe('true');
  fireEvent.error(first);
  const replacement = view.container.querySelector('video')!;
  expect(replacement).not.toBe(first);
  fireEvent(canvas, pointer('pointerup', 875));
  Object.defineProperty(replacement, 'duration', { value: 12 });
  fireEvent.loadedMetadata(replacement);
  expect(replacement.currentTime).toBe(8.75);
  expect(replacement.dataset.scrubbing).toBeUndefined();
  expect(first.dataset.scrubbing).toBeUndefined();
  expect(play).toHaveBeenCalledOnce();
  expect(play.mock.contexts[0]).toBe(replacement);
});

it('keeps corrections on silence, failure and rejection, then saves an undo across reopening', async () => {
  const generate = vi
    .fn()
    .mockResolvedValueOnce([])
    .mockRejectedValueOnce(new Error('offline'))
    .mockResolvedValue([line('Replacement')]);
  const { calls, view, transcript } = editor(generate);
  expect(await screen.findByDisplayValue('Corrected')).toBeEnabled();
  fireEvent.click(screen.getByText('Style', { selector: 'summary' }));
  fireEvent.click(screen.getByLabelText('Caption font'));
  expect(screen.getByRole('option', { name: /Import font/i })).toBeInTheDocument();
  fireEvent.click(screen.getByRole('option', { name: 'Bold Impact' }));
  fireEvent.click(screen.getByText('Advanced', { selector: 'summary' }));
  fireEvent.click(screen.getByLabelText('Caption model'));
  fireEvent.click(screen.getByRole('option', { name: 'Parakeet · Most accurate' }));
  await waitFor(() =>
    expect(calls).toContainEqual(['set_caption_model', { modelId: 'parakeet-tdt-0.6b-v3' }]),
  );
  expect(calls.some(([n]) => n === 'update_config')).toBe(false);
  fireEvent.click(screen.getByLabelText('Audio track for captions'));
  fireEvent.click(screen.getByRole('option', { name: 'Voice chat' }));
  fireEvent.click(button(/Regenerate/));
  expect(await screen.findByText(/No speech found/)).toBeInTheDocument();
  expect(generate.mock.calls[0][0]).toMatchObject({
    trackIndex: 3,
    modelId: 'parakeet-tdt-0.6b-v3',
  });
  fireEvent.click(button(/Regenerate/));
  await waitFor(() =>
    expect(useStudioStore.getState().pushToast).toHaveBeenCalledWith(
      'error',
      expect.stringContaining('offline'),
    ),
  );
  expect(screen.getByDisplayValue('Corrected')).toBeEnabled();
  fireEvent.click(button(/Regenerate/));
  fireEvent.click(await screen.findByText('Keep current'));
  expect(screen.getByDisplayValue('Corrected')).toBeEnabled();
  expect(calls.some(([name]) => name === 'save_transcript')).toBe(false);
  fireEvent.click(button(/Regenerate/));
  fireEvent.click(await screen.findByText('Replace'));
  await waitFor(() => expect(transcript()[0].text).toBe('Replacement'), { timeout: 4000 });
  fireEvent.click(button('Undo replacement'));
  await waitFor(() => expect(transcript()[0].text).toBe('Corrected'), { timeout: 4000 });
  view.unmount();
  render(<EditorView />);
  expect(await screen.findByDisplayValue('Corrected')).toBeEnabled();
  expect(screen.getByLabelText('Audio track for captions')).toHaveTextContent('Voice chat');
}, 16000);

it('cancels just this caption job and ignores a late recognition result', async () => {
  let finish!: (v: unknown) => void;
  const { calls } = editor(
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  );
  await screen.findByDisplayValue('Corrected');
  fireEvent.click(button(/Regenerate/));
  await waitFor(() => expect(calls.some(([n]) => n === 'generate_captions')).toBe(true));
  const req = calls.find(([n]) => n === 'generate_captions')![1] as { requestId: string };
  fireEvent.click(button('Cancel'));
  await waitFor(() =>
    expect(calls).toContainEqual(['cancel_captions', { requestId: req.requestId }]),
  );
  await act(async () => finish([line('Late')]));
  expect(screen.getByDisplayValue('Corrected')).toBeEnabled();
  expect(screen.queryByText('Replace')).toBeNull();
  expect(calls.some(([n]) => n === 'save_transcript')).toBe(false);
});

it('avoids overwriting a transcript when the DB read fails', async () => {
  const { calls, view } = editor(
    () => [],
    () => {
      throw Error('DB busy');
    },
  );
  expect(await screen.findByText(/load your saved captions/)).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /Generate captions/i })).toBeNull();
  view.unmount();
  expect(calls.some(([n]) => n === 'save_transcript')).toBe(false);
});

it('shows microphone input only for a live test and hides feedback on mute', async () => {
  mockCommands({});
  useStudioStore.setState({
    daemonStatus: { ...status, voice_test: [11000, null], voice_test_level: 23 },
  });
  render(<SettingsView />);
  fireEvent.click(button('Commands'));
  expect(screen.getByRole('meter', { name: 'Microphone input' })).toHaveAttribute(
    'aria-valuenow',
    '23',
  );
  expect(screen.getByText('Low input')).toBeInTheDocument();
  for (const [level, label] of [
    [0, 'No input'],
    [39, 'Low input'],
    [40, 'Mic active'],
  ] as const) {
    act(() =>
      useStudioStore.setState({
        daemonStatus: { ...status, voice_test: [9900, null], voice_test_level: level },
      }),
    );
    expect(screen.getByText(label)).toBeInTheDocument();
  }
  act(() =>
    useStudioStore.setState({
      daemonStatus: { ...status, voice_test: [0, 'Too quiet. Move closer to the microphone.'] },
    }),
  );
  expect(screen.queryByRole('meter')).toBeNull();
  expect(screen.getByText(/Too quiet/)).toBeInTheDocument();
  act(() =>
    useStudioStore.setState({
      daemonStatus: {
        ...status,
        privacy_mode_active: true,
        voice_test: [8000, 'private phrase'],
        voice_test_level: 75,
      },
    }),
  );
  expect(screen.queryByRole('meter')).toBeNull();
  expect(screen.queryByText('private phrase')).toBeNull();
});

it('separates apply, retry and shortcut testing from draft changes', async () => {
  const calls = mockCommands({ retry_camera: () => null, capture_control: () => null });
  useStudioStore.setState({
    daemonStatus: { ...status, facecam: { ...status.facecam!, state: 'unavailable' } },
  });
  render(<SettingsView />);
  fireEvent.click(button('Audio & camera'));
  const field = screen.getByLabelText('Voice chat apps (separate track)');
  fireEvent.change(field, { target: { value: 'Discord, TeamSpeak' } });
  fireEvent.click(button('Retry'));
  await waitFor(() => expect(calls.some(([n]) => n === 'retry_camera')).toBe(true));
  expect(screen.getByDisplayValue('Discord, TeamSpeak')).toBeInTheDocument();
  fireEvent.click(button('Commands'));
  expect(screen.getByText('Fallback only')).toBeInTheDocument();
  fireEvent.click(button('Test shortcuts'));
  await waitFor(() => expect(calls.some(([n]) => n === 'capture_control')).toBe(true));
  act(() =>
    useStudioStore.setState({ daemonStatus: { ...status, shortcut_test: [9000, 'Alt+F10'] } }),
  );
  expect(screen.getByText('Alt+F10 detected')).toBeInTheDocument();
  await waitFor(() =>
    expect(calls).toContainEqual(['capture_control', { action: 'end_test_keys', id: null }]),
  );
  act(() => useStudioStore.setState({ daemonStatus: status }));
  expect(screen.getByText(/Alt\+F10 detected · No action/)).toBeInTheDocument();
  await waitFor(() => expect(button('Alt+F10')).toBeEnabled());
  fireEvent.click(button('Alt+F10'));
  fireEvent.keyDown(window, { key: 'F5', code: 'F5', altKey: true });
  expect(button('Alt+F5')).toBeInTheDocument();
  expect(button('Test shortcuts')).toBeDisabled();
  expect(calls.some(([n]) => n === 'update_config')).toBe(false);
  fireEvent.click(button('Revert'));
  expect(button('Alt+F10')).toBeInTheDocument();
  fireEvent.click(button('Audio & camera'));
  expect(screen.getByDisplayValue('Discord')).toBeInTheDocument();
});

it('keeps Stop visible despite disabled preferences, a delayed stop and an unavailable service', async () => {
  const calls = mockCommands({
    stop_camera: () => {
      throw new Error('Shutdown pending');
    },
    get_config: () => config,
  });
  render(<LiveBufferView />);
  expect(screen.getByText('58.9 fps')).toBeInTheDocument();
  expect(screen.getByText('59.7 fps')).toBeInTheDocument();
  fireEvent.click(button('Retry camera stop'));
  await waitFor(() => expect(calls.some(([n]) => n === 'stop_camera')).toBe(true));
  await waitFor(() => expect(button('Retry camera stop')).toBeEnabled());
  expect(calls.some(([n]) => n === 'update_config')).toBe(false);
  act(() =>
    useStudioStore.setState({
      daemonStatus: { ...status, facecam: { ...status.facecam!, state: 'stopping' } },
    }),
  );
  expect(screen.getByText('Stopping camera…')).toBeInTheDocument();
  act(() =>
    useStudioStore.setState({
      daemonStatus: null,
      daemonConnected: false,
      cameraUnconfirmed: true,
    }),
  );
  expect(screen.getByText('Camera status unknown')).toBeInTheDocument();
  expect(button('Retry camera stop')).toBeEnabled();
  act(() =>
    useStudioStore.setState({
      daemonStatus: {
        ...status,
        facecam: { ...status.facecam!, state: 'off', recording: false, replay: false },
      },
      cameraUnconfirmed: false,
      daemonConnected: true,
    }),
  );
  expect(screen.queryByRole('button', { name: /camera stop/i })).toBeNull();
});

it('plays unmodified sources, requires a render for cuts, HDR, custom mixes and subtitles', () => {
  const plan = defaultEdit(10000, tracks);
  expect(sourcePreview(plan, tracks, false)).toBe('audio');
  expect(hasExcludedSpeech(plan, tracks)).toBe(false);
  expect(sourcePreview(plan, tracks, true)).toBeNull();
  expect(sourcePreview({ ...plan, burn_captions: true }, tracks, false)).toBeNull();
  expect(
    sourcePreview({ ...plan, middle_cuts: [{ start_ms: 2000, end_ms: 2500 }] }, tracks, false),
  ).toBeNull();
  plan.tracks[2].muted = true;
  expect(hasExcludedSpeech(plan, tracks)).toBe(true);
  expect(sourcePreview(plan, tracks, false)).toBeNull();
  plan.tracks.forEach((t) => (t.muted = true));
  expect(sourcePreview(plan, tracks, false)).toBe('silent');
  expect(discordSize(25)).toBe(25);
  rememberDiscordSize(50);
  expect(discordSize(25)).toBe(50);
});

it('keeps a recent gameplay warning visible after switching back without changing quality', () => {
  useStudioStore.setState({
    daemonStatus: {
      ...status,
      game_in_foreground: false,
      health: { ...status.health, recent_low_fps: 6 },
    },
  });
  render(<LiveBufferView />);
  expect(screen.getByText(/Capture dropped to 6 of 60 fps/)).toBeInTheDocument();
  expect(useStudioStore.getState().config?.recording.cqp).toBe(16);
  act(() => useStudioStore.setState({ daemonStatus: status }));
  expect(screen.queryByText(/Capture dropped/)).toBeNull();
});

it('turns off caption export when sound is muted but keeps the editable text', async () => {
  editor(() => []);
  const toggle = await screen.findByLabelText('Include in export');
  fireEvent.click(toggle);
  expect(toggle).toBeChecked();
  fireEvent.click(button(/Mute Microphone/i));
  expect(toggle).not.toBeChecked();
  expect(screen.getByDisplayValue('Corrected')).toBeInTheDocument();
  fireEvent.click(toggle);
  expect(screen.getByText(/Captions may show words/)).toBeInTheDocument();
  fireEvent.click(screen.getAllByRole('button', { name: 'Mute 1.5s' })[0]);
  expect(toggle).not.toBeChecked();
});

it('shows a closed recording track independently of a camera reconnected for replay', () => {
  useStudioStore.setState({
    config: { ...config, facecam: { ...config.facecam!, replay: true, recording: true } },
    daemonStatus: {
      ...status,
      facecam: { ...status.facecam!, recording: false, recording_ended: true },
    },
  });
  render(<LiveBufferView />);
  expect(screen.getByText('Camera track ended')).toBeInTheDocument();
  expect(screen.getByText('Camera on')).toBeInTheDocument();
  expect(screen.queryByText('Camera enabled')).toBeNull();
});

it('never opens a neighbor while an editor deep link is missing or in Trash', async () => {
  useStudioStore.setState({
    selectedClipId: 'requested',
    clips: [clip, { ...clip, id: 'requested', deleted_at: 2 }],
  });
  const { calls, view } = editor(() => []);
  expect(screen.getByText('Clip unavailable')).toBeInTheDocument();
  expect(view.container.querySelector('video')).toBeNull();
  expect(calls.some(([cmd]) => cmd === 'open_clip_media' || cmd === 'get_clip_edit')).toBe(false);
  act(() => useStudioStore.setState({ clips: [clip, { ...clip, id: 'requested' }] }));
  await screen.findByDisplayValue('Corrected');
  expect(calls.filter(([cmd]) => cmd === 'open_clip_media')).toEqual([
    ['open_clip_media', expect.objectContaining({ clipId: 'requested' })],
  ]);
  act(() => useStudioStore.getState().removeClipsLocally(['requested']));
  expect(screen.getByText('Clip unavailable')).toBeInTheDocument();
  expect(view.container.querySelector('video')).toBeNull();
  expect(
    calls.some(
      ([cmd, args]) => cmd === 'release_media' && JSON.stringify(args).includes('test-requested'),
    ),
  ).toBe(true);
});

it('keeps the current edit when saving fails during navigation, then retries the same snapshot', async () => {
  useStudioStore.setState({ activeView: 'editor' });
  const write = vi.spyOn(api, 'saveClipEdit').mockRejectedValue(new Error('disk full'));
  const { calls } = editor(() => []);
  const input = await screen.findByDisplayValue('Corrected');
  fireEvent.keyDown(window, { key: 'i' });
  fireEvent.click(button('Cut 2.5s'));
  fireEvent.change(input, { target: { value: 'Follow the trim' } });
  act(() => useStudioStore.getState().setActiveView('library'));
  const stay = await screen.findByRole('button', { name: 'Stay' });
  expect(useStudioStore.getState().activeView).toBe('editor');
  expect(write).toHaveBeenCalledWith(
    'one',
    expect.objectContaining({ middle_cuts: expect.any(Array) }),
    'original',
    expect.arrayContaining([expect.objectContaining({ text: 'Follow the trim' })]),
  );
  fireEvent.click(stay);
  expect(screen.getByDisplayValue('Follow the trim')).toBeInTheDocument();
  act(() => useStudioStore.getState().openClipInEditor('two'));
  expect(useStudioStore.getState().selectedClipId).toBe('one');
  write.mockRestore();
  fireEvent.click(await screen.findByRole('button', { name: 'Retry' }));
  await waitFor(() => expect(useStudioStore.getState().selectedClipId).toBe('two'));
  expect(calls.some(([cmd]) => cmd === 'save_clip_edit')).toBe(true);
  expect(Object.keys(localStorage).filter((k) => k.startsWith('truongclips.draft.'))).toHaveLength(
    0,
  );
});

it('recovers a failed caption save on remount and only discards it on request', async () => {
  useStudioStore.setState({ activeView: 'editor' });
  const save = vi.spyOn(api, 'saveTranscript').mockRejectedValue(new Error('read only'));
  const { view } = editor(() => []);
  fireEvent.change(await screen.findByDisplayValue('Corrected'), {
    target: { value: 'Keep this line' },
  });
  view.unmount();
  await waitFor(() => expect(save).toHaveBeenCalled());
  expect(Object.keys(localStorage).some((k) => k.startsWith('truongclips.draft.'))).toBe(true);
  const reopened = render(<EditorView />);
  await screen.findByDisplayValue('Keep this line');
  act(() => useStudioStore.getState().showLibrary('all'));
  fireEvent.click(await screen.findByRole('button', { name: 'Discard' }));
  expect(useStudioStore.getState().activeView).toBe('library');
  reopened.unmount();
  expect(Object.keys(localStorage).filter((k) => k.startsWith('truongclips.draft.'))).toHaveLength(
    0,
  );
  render(<EditorView />);
  await screen.findByDisplayValue('Corrected');
});

it('does not restore edits for the same clip ID and size after file replacement', async () => {
  const key = 'truongclips.draft.1/one/old-revision';
  localStorage.setItem(
    key,
    JSON.stringify({ id: 'one', revision: 'old-revision', captions: [line('Wrong version')] }),
  );
  editor(() => []);
  await screen.findByDisplayValue('Corrected');
  expect(screen.queryByDisplayValue('Wrong version')).toBeNull();
  expect(localStorage.getItem(key)).not.toBeNull();
});

it('closes an abandoned media request that resolves after switching clips', async () => {
  let open!: (t: api.PlaybackTicket) => void;
  vi.spyOn(api, 'openClipMedia').mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        open = resolve;
      }),
  );
  const { calls, view } = editor(() => []);
  act(() =>
    useStudioStore.setState({ selectedClipId: 'two', clips: [clip, { ...clip, id: 'two' }] }),
  );
  await screen.findByDisplayValue('Corrected');
  await act(async () => open({ token: 'unused', revision: 'original', stream: null }));
  expect(calls).toContainEqual(['release_media', { tokens: ['unused'] }]);
  expect(view.container.querySelector('video')?.src).toContain('test-two');
});

it('allows a cut edge to move a frame at a time and retains keyboard focus', async () => {
  editor(() => []);
  await screen.findByDisplayValue('Corrected');
  fireEvent.click(button('Cut 2.5s'));
  const end = screen.getByRole('slider', { name: 'Adjust cut 1 end' });
  expect(end.tabIndex).toBe(0);
  end.focus();
  const before = Number(end.getAttribute('aria-valuenow'));
  fireEvent.keyDown(end, { key: 'ArrowRight' });
  expect(Number(end.getAttribute('aria-valuenow'))).toBe(before + 17);
  expect(end).toHaveFocus();
  expect(end.getAttribute('aria-valuetext')).toMatch(/\d:\d\d\.\d{3}/);
});
