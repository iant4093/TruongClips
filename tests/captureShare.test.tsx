import { mockConvertFileSrc } from '@tauri-apps/api/mocks';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { QuickShareHost } from '../src/components/QuickShare';
import { SaveCards, SaveActivity } from '../src/components/SaveCards';
import { CommandSettings, commandConflict } from '../src/components/CommandSettings';
import { defaultEdit, shareTimeline, parseClipTracks, shareEdit } from '../src/lib/clipEdit';
import { useStudioStore } from '../src/store/useStudioStore';
import type { AppConfig, ClipRecord, ClipTrackMeta, DaemonStatus } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

const tracks = ['mix', 'game', 'voice', 'system_other', 'mic'].map((role, index) => ({
  role,
  index,
  label: ['All Audio', 'Game', 'Voice chat', 'System', 'Mic'][index],
})) as ClipTrackMeta[];
const clip = {
  id: 'match',
  game_name: 'Siege',
  duration_ms: 60000,
  file_path: 'source.mp4',
  is_hdr: true,
  tracks_json: JSON.stringify(tracks),
  file_size_bytes: 1000,
} as ClipRecord;
const draft = {
  export: { discord_default_target_mb: 10 },
  ai: { wake_word_phrase: 'Clip that', wake_word_enabled: true },
  buffer: { duration_secs: 120 },
  hotkeys: {
    save_replay: 'Alt+F10',
    toggle_recording: 'Alt+F9',
    drop_bookmark: 'Alt+F8',
    toggle_privacy_mode: 'Alt+M',
  },
} as AppConfig;
beforeEach(() => {
  mockConvertFileSrc('windows');
  localStorage.clear();
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true;
  };
  HTMLDialogElement.prototype.close = function () {
    this.open = false;
  };
  useStudioStore.setState({
    config: draft,
    clips: [clip],
    shareClipId: clip.id,
    refreshLibrary: vi.fn().mockResolvedValue(undefined),
  });
});
afterEach(async () => {
  await resetTauriMock();
  useStudioStore.setState(useStudioStore.getInitialState(), true);
});

it('builds an opt-in offset rule and detects conflicting aliases and shortcuts', () => {
  const change = vi.fn();
  render(
    <CommandSettings
      draft={draft}
      change={change}
      isMac={false}
      readKeys={() => null}
      unsaved={false}
    />,
  );
  fireEvent.click(screen.getByRole('button', { name: 'Clip 30 seconds ago' }));
  const cfg = change.mock.calls[0][0] as AppConfig;
  const rule = cfg.hotkeys.commands![0];
  expect(rule).toMatchObject({
    before_secs: 15,
    after_secs: 15,
    offset_secs: 30,
    phrases: ['Clip {offset} ago'],
  });
  expect(commandConflict(cfg)).toBe('');
  rule.phrases.push('Clip THAT!');
  expect(commandConflict(cfg)).toContain('Phrase');
  rule.phrases.pop();
  rule.phrases.push('Clip 30s ago');
  expect(commandConflict(cfg)).toContain('time template');
  rule.phrases.pop();
  rule.shortcut = 'ALT+F10';
  expect(commandConflict(cfg)).toContain('shortcut');
  expect(draft.hotkeys.commands).toBeUndefined();
});
it('never truncates a saved cut or mute list when preparing a share', () => {
  const edit = defaultEdit(2000, tracks);
  const ranges = Array.from({ length: 65 }, (_, i) => ({ start_ms: i * 10, end_ms: i * 10 + 5 }));
  edit.middle_cuts = ranges;
  expect(() => shareTimeline(edit, 2000)).toThrow(/64 cuts/);
  edit.middle_cuts = [];
  edit.tracks[0].spot_mutes = ranges;
  expect(() => shareTimeline(edit, 2000)).toThrow(/64 muted/);
  edit.tracks[0].spot_mutes = [];
  edit.middle_cuts = [{ start_ms: 50, end_ms: 2000 }];
  expect(() => shareTimeline(edit, 2000).range(0, 50)).toThrow(/0.2 seconds/);
});

it('maps the last 15s across overlapping cuts, selecting the correct side of a splice', () => {
  const edit = defaultEdit(60000, tracks);
  edit.trim_start_ms = 5000;
  edit.trim_end_ms = 55000;
  edit.middle_cuts = [
    { start_ms: 38000, end_ms: 43000 },
    { start_ms: 42000, end_ms: 46000 },
  ];
  const before = JSON.stringify(edit);
  const timeline = shareTimeline(edit, 60000);
  expect(timeline.length).toBe(42000);
  expect(timeline.range(27000, 42000)).toMatchObject({
    trim_start_ms: 32000,
    trim_end_ms: 55000,
    middle_cuts: edit.middle_cuts,
  });
  expect(timeline.range(0, 33000).trim_end_ms).toBe(38000);
  expect(timeline.range(33000, 42000)).toMatchObject({ trim_start_ms: 46000, middle_cuts: [] });
  expect(() => timeline.range(0, 0)).toThrow();
  expect(JSON.stringify(edit)).toBe(before);
});
it('shows distinct saves and cancels just the selected replay', async () => {
  const calls = mockCommands({ capture_control: () => 'OK' });
  const defaults = {
    session: false,
    can_undo: false,
    wait_ms: 0,
    remaining_ms: 0,
    clip_id: null,
    detail: null,
    file_path: null,
  };
  useStudioStore.setState({
    refreshDaemon: vi.fn().mockResolvedValue(undefined),
    daemonStatus: {
      saves: [
        {
          ...defaults,
          id: 'a',
          game: 'Game',
          phase: 'collecting',
          remaining_ms: 3400,
          wait_ms: 5000,
          can_undo: true,
          requested_secs: 20,
          created_ms: 123,
        },
        {
          ...defaults,
          id: 'b',
          game: 'Session',
          phase: 'finishing',
          session: true,
          requested_secs: 0,
          created_ms: 124,
        },
        {
          ...defaults,
          id: 'c',
          game: 'Other',
          phase: 'indexing',
          file_path: 'test.mp4',
          requested_secs: 30,
          created_ms: 125,
        },
      ],
    } as DaemonStatus,
  });
  render(<SaveCards />);
  expect(screen.getByText(/Capturing reactions · 4s/)).toBeInTheDocument();
  expect(screen.getByText('Finishing recording')).toBeInTheDocument();
  expect(screen.getByText(/Saved · Adding/)).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  await waitFor(() =>
    expect(calls).toContainEqual(['capture_control', { action: 'undo', id: 'a' }]),
  );
});
it('keeps saved audio edits, excludes the composite and retries a locked clipboard without encoding twice', async () => {
  const saved = defaultEdit(60000, tracks);
  saved.tracks[1].sync_offset_ms = -35;
  saved.tracks[2].muted = false;
  saved.tracks[4].spot_mutes = [{ start_ms: 50100, end_ms: 51000 }];
  saved.burn_captions = true;
  let copies = 0;
  const calls = mockCommands({
    has_captions: () => true,
    get_clip_edit: () => ({
      trim_start_ms: 3000,
      trim_end_ms: 58000,
      middle_cuts_json: '[{"start_ms":46000,"end_ms":49000}]',
      track_settings_json: JSON.stringify(saved),
      crop_json: JSON.stringify(saved.crop),
    }),
    clipboard_revision: () => 44,
    discord_copy_path: () => '/exports/match.mp4',
    enqueue_and_run_export: () => ({ status: 'completed' }),
    copy_file_to_clipboard: () => {
      if (++copies === 1) throw new Error('busy');
    },
  });
  render(<QuickShareHost />);
  fireEvent.click(await screen.findByRole('button', { name: 'Last 15s' }));
  expect(screen.getByLabelText('Include captions')).not.toBeChecked();
  expect(screen.getByText(/Captions may show words from muted audio/)).toBeInTheDocument();
  fireEvent.click(screen.getByLabelText('Include captions'));
  expect(screen.getByLabelText('Include captions')).toBeChecked();
  fireEvent.click(screen.getByLabelText('Voice chat'));
  expect(screen.getByLabelText('Include captions')).not.toBeChecked();
  fireEvent.click(screen.getByRole('button', { name: '25 MB' }));
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  expect(await screen.findByText(/Clipboard unavailable/)).toBeInTheDocument();
  const job = calls.find(([name]) => name === 'enqueue_and_run_export')?.[1];
  expect(job).toMatchObject({
    clipId: clip.id,
    preset: 'discord25_mb',
    edit: {
      trim_start_ms: 40000,
      trim_end_ms: 58000,
      burn_captions: false,
      tracks: [
        { muted: true },
        { sync_offset_ms: -35 },
        { muted: true },
        { muted: false },
        { spot_mutes: saved.tracks[4].spot_mutes },
      ],
    },
  });
  fireEvent.click(screen.getByRole('button', { name: 'Copy again' }));
  expect(await screen.findByText('Copied to clipboard')).toBeInTheDocument();
  expect(calls.filter(([n]) => n === 'enqueue_and_run_export')).toHaveLength(1);
  expect(calls.find(([n]) => n === 'save_clip_edit')).toBeUndefined();
});
it('does not overwrite a clipboard changed while exporting', async () => {
  let revision = 0;
  const calls = mockCommands({
    get_clip_edit: () => null,
    clipboard_revision: () => ++revision,
    discord_copy_path: () => '/exports/out.mp4',
    enqueue_and_run_export: () => ({ status: 'completed' }),
  });
  render(<QuickShareHost />);
  await waitFor(() =>
    expect(screen.getByRole('button', { name: 'Copy for Discord' })).toBeEnabled(),
  );
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  expect(await screen.findByText(/replace the current clipboard/)).toBeInTheDocument();
  expect(calls.some(([n]) => n === 'copy_file_to_clipboard')).toBe(false);
});

it('minimizes one share, cancels that request and immediately permits a fresh export', async () => {
  let rejectFirst!: (reason: string) => void;
  let requestId = '';
  let attempts = 0;
  const calls = mockCommands({
    get_clip_edit: () => null,
    list_export_jobs: () => [],
    clipboard_revision: () => 7,
    discord_copy_path: () => '/exports/example.mp4',
    enqueue_and_run_export: (args) => {
      if (++attempts > 1) return { status: 'completed' };
      requestId = String(args.requestId);
      return new Promise((_, reject) => {
        rejectFirst = reject;
      });
    },
    cancel_export: (args) => {
      if (args.requestId !== requestId) throw new Error('wrong request');
      rejectFirst('Canceled.');
      return true;
    },
    copy_file_to_clipboard: () => undefined,
  });
  render(<QuickShareHost />);
  await waitFor(() =>
    expect(screen.getByRole('button', { name: 'Copy for Discord' })).toBeEnabled(),
  );
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  await waitFor(() => expect(attempts).toBe(1));
  fireEvent.click(await screen.findByRole('button', { name: 'Minimize' }));
  act(() => useStudioStore.setState({ activeView: 'live', clips: [{ ...clip }] }));
  fireEvent.click(await screen.findByRole('button', { name: /Quick Share.*Exporting/ }));
  fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }));
  expect(await screen.findByText('Export canceled.')).toBeInTheDocument();
  expect(calls.filter(([name]) => name === 'copy_file_to_clipboard')).toHaveLength(0);
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  await screen.findByText('Copied to clipboard');
  expect(attempts).toBe(2);
  expect(calls).toContainEqual([
    'copy_file_to_clipboard',
    { path: '/exports/example.mp4', expected: 7 },
  ]);
  expect(useStudioStore.getState().refreshLibrary).not.toHaveBeenCalled();
});

it('labels a single combined track and never synthesizes separate mic controls', async () => {
  useStudioStore.setState({ clips: [{ ...clip, tracks_json: JSON.stringify([tracks[0]]) }] });
  const calls = mockCommands({
    get_clip_edit: () => null,
    clipboard_revision: () => 1,
    discord_copy_path: () => '/exports/mixed.mp4',
    enqueue_and_run_export: () => ({ status: 'completed' }),
    copy_file_to_clipboard: () => undefined,
    list_export_jobs: () => [],
  });
  render(<QuickShareHost />);
  const mixed = await screen.findByRole('checkbox', { name: 'Combined audio' });
  expect(mixed).toBeChecked();
  expect(screen.queryByLabelText('Mic')).toBeNull();
  fireEvent.click(mixed);
  fireEvent.click(screen.getByRole('button', { name: '50 MB' }));
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  await screen.findByText('Copied to clipboard');
  expect(calls.find(([n]) => n === 'enqueue_and_run_export')?.[1]).toMatchObject({
    preset: 'discord50_mb',
    edit: { tracks: [{ track_index: 0, muted: true }] },
  });
});

it('uses the same status for the indicator and the recording card while finishing', () => {
  useStudioStore.setState({
    daemonStatus: {
      saves: [
        {
          id: 'rec',
          session: true,
          phase: 'finishing',
          can_undo: false,
          game: 'Game',
          created_ms: 1,
          wait_ms: 0,
          remaining_ms: 0,
          requested_secs: 0,
          detail: null,
          file_path: null,
          clip_id: null,
        },
      ],
    } as DaemonStatus,
  });
  render(
    <>
      <SaveActivity />
      <SaveCards />
    </>,
  );
  expect(screen.getAllByText(/Finishing recording/)).toHaveLength(2);
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull();
});

it('acknowledges a manual save immediately and refreshes once after a recording transition', async () => {
  const status = {
    clips_saved: 3,
    game_in_foreground: false,
    saves: [],
  } as unknown as DaemonStatus;
  const calls = mockCommands({
    trigger_save_replay: () => 'Saving replay…',
    get_daemon_status: () => ({ connected: true, status: { ...status } }),
  });
  const studio = useStudioStore.getState();
  useStudioStore.setState({ daemonStatus: { ...status } });
  const accepting = studio.triggerSaveReplay();
  expect(useStudioStore.getState().pendingReplayRequests).toBe(1);
  await accepting;
  expect(calls.filter(([name]) => name === 'trigger_save_replay')).toHaveLength(1);
  expect(useStudioStore.getState().pendingReplayRequests).toBe(0);
  expect(studio.refreshLibrary).not.toHaveBeenCalled();
  status.clips_saved = 4;
  useStudioStore.setState({ recordingBusy: true });
  await studio.refreshDaemon();
  expect(studio.refreshLibrary).not.toHaveBeenCalled();
  useStudioStore.setState({ recordingBusy: false });
  status.game_in_foreground = true;
  await studio.refreshDaemon();
  expect(studio.refreshLibrary).not.toHaveBeenCalled();
  status.game_in_foreground = false;
  await studio.refreshDaemon();
  await studio.refreshDaemon();
  expect(studio.refreshLibrary).toHaveBeenCalledTimes(1);
});

it('refuses stale or malformed audio selections and mutes a composite listed after separate tracks', () => {
  const stale = { ...clip, tracks_json: '[null]' };
  expect(() => shareEdit(stale, parseClipTracks(stale.tracks_json), null)).toThrow(
    /could not be verified/,
  );
  expect(shareEdit({ ...clip, tracks_json: '[]' }, [], null).tracks).toEqual([]);
  const reordered = [...tracks.slice(1), tracks[0]];
  const edit = shareEdit(clip, reordered, null);
  expect(edit.tracks.find((t) => t.track_index === 0)?.muted).toBe(true);
  const saved = {
    clip_id: clip.id,
    trim_start_ms: 0,
    trim_end_ms: null,
    middle_cuts_json: '[]',
    track_settings_json: JSON.stringify({ tracks: [{ track_index: 99, muted: true }] }),
    crop_json: '{}',
    updated_at: 0,
  };
  expect(() => shareEdit(clip, tracks, saved)).toThrow(/do not match/);
});

it('discards an export that was moved or overwritten instead of retrying the stale file', async () => {
  let jobs = 0;
  const calls = mockCommands({
    get_clip_edit: () => null,
    clipboard_revision: () => 17,
    discord_copy_path: () => '/exports/clutch.mp4',
    enqueue_and_run_export: () => ({ status: 'completed', stamp: 'stamp-' + ++jobs }),
    copy_file_to_clipboard: ({ stamp }) => {
      if (stamp === 'stamp-1') throw 'prepared_file_changed';
    },
    list_export_jobs: () => [],
  });
  render(<QuickShareHost />);
  await waitFor(() =>
    expect(screen.getByRole('button', { name: 'Copy for Discord' })).toBeEnabled(),
  );
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  expect(await screen.findByText(/changed or is missing/)).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Copy again' })).not.toBeInTheDocument();
  expect(jobs).toBe(1);
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  await screen.findByText('Copied to clipboard');
  expect(jobs).toBe(2);
  expect(calls).toContainEqual([
    'copy_file_to_clipboard',
    { path: '/exports/clutch.mp4', expected: 17, stamp: 'stamp-2' },
  ]);
});

it('opens one named Quick Share dialog and dismisses it without exporting', async () => {
  const calls = mockCommands({ get_clip_edit: () => null });
  render(<QuickShareHost />);
  const dialog = await screen.findByRole('dialog', { name: 'Quick Share' });
  await screen.findByRole('button', { name: 'Copy for Discord' });
  expect(dialog).toHaveClass('share-dialog');
  fireEvent(dialog, new Event('cancel', { cancelable: true }));
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(useStudioStore.getState().shareClipId).toBeNull();
  expect(calls.some(([n]) => n === 'enqueue_and_run_export')).toBe(false);
});

it('previews once and offers the first clipboard copy with an accurate label', async () => {
  const calls = mockCommands({
    get_clip_edit: () => null,
    discord_copy_path: () => '/exports/review.mp4',
    clipboard_revision: () => 22,
    keep_share_preview: () => ({
      status: 'completed',
      output_path: '/exports/review.mp4',
      stamp: 'kept',
    }),
    enqueue_and_run_export: () => ({
      status: 'completed',
      output_path: '',
      playback: { token: 'temp', stream: null },
    }),
    copy_file_to_clipboard: () => {},
  });
  render(<QuickShareHost />);
  fireEvent.click(await screen.findByRole('button', { name: 'Render preview' }));
  await screen.findByRole('button', { name: 'Back' });
  expect(calls.find(([name]) => name === 'enqueue_and_run_export')?.[1]).toMatchObject({
    previewOnly: true,
    quickShare: true,
    outputPath: '',
    sourceRevision: 'original',
  });
  expect(calls.some(([name]) => name === 'discord_copy_path')).toBe(false);
  expect(screen.queryByRole('button', { name: 'Show file' })).toBeNull();
  expect(calls.some(([name]) => name === 'copy_file_to_clipboard')).toBe(false);
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  expect(await screen.findByText('Copied to clipboard')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Copy again' })).toBeEnabled();
  expect(calls.filter(([name]) => name === 'enqueue_and_run_export')).toHaveLength(1);
  expect(calls).toContainEqual([
    'keep_share_preview',
    { token: 'temp', outputPath: '/exports/review.mp4' },
  ]);
  expect(screen.getByRole('button', { name: 'Show file' })).toBeEnabled();
  fireEvent.click(screen.getByRole('button', { name: 'Close' }));
  await waitFor(() => expect(calls).toContainEqual(['release_media', { tokens: ['temp'] }]));
});
