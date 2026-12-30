import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

// The shared update card listens for download progress; there is no app backend in these tests.
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn().mockResolvedValue(() => {}),
  emit: vi.fn().mockResolvedValue(undefined),
}));
import { listen } from '@tauri-apps/api/event';
import App from '../src/App';
import { mockCommands, resetTauriMock } from './tauriMock';
import { mockConvertFileSrc } from '@tauri-apps/api/mocks';
import * as api from '../src/lib/tauri';
import { useStudioStore } from '../src/store/useStudioStore';

const sampleClip = {
  id: 'clip-1',
  file_path: 'C:/Videos/Valorant/Valorant 2026.11.27 - 12.00.00.00.DVR.mp4',
  drive_uuid: 'VOL-1',
  game_name: 'Valorant',
  session_id: 'session-20261127',
  created_at: 1795723200,
  duration_ms: 42000,
  width: 1920,
  height: 1080,
  fps: 60,
  codec: 'hevc',
  is_hdr: true,
  file_size_bytes: 52428800,
  cover_frame_ms: null,
  tracks_json:
    '[{"index":0,"role":"game","label":"Game","codec":"aac","sample_rate_hz":48000,"channels":2},{"index":1,"role":"mic","label":"Microphone","codec":"aac","sample_rate_hz":48000,"channels":1}]',
  health_json: '{"dropped_frames":0,"avg_fps":60}',
  watched_at: null,
  is_favorite: false,
  deleted_at: null,
};

describe('TruongClips Studio Shell', () => {
  beforeEach(() => {
    const canvas = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null);
    window.localStorage.removeItem('truongclips.clips.seen.v1');
    useStudioStore.setState({
      activeView: 'library',
      windowHidden: false,
      libraryScope: 'all',
      selectedClipId: null,
      appInfo: null,
      config: null,
      loading: false,
      daemonConnected: false,
      daemonStatus: null,
      daemonError: null,
      clips: [],
      unseenClipIds: [],
      highlightedNewClipIds: [],
      trashedClips: [],
      collections: [],
      tags: [],
      storage: [],
      exportJobs: [],
      monitors: [],
      audioDevices: [],
      competingRecorders: [],
      macPermissions: null,
      whisperModels: [],
      hydrate: vi.fn().mockResolvedValue(undefined),
    });
    return () => canvas.mockRestore();
  });

  it('renders Codex Dark shell with primary navigation and empty clip library', async () => {
    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('TruongClips')).toBeInTheDocument();
    });
    expect(screen.getByRole('heading', { name: 'Clips' })).toBeInTheDocument();
    expect(screen.getByText('No clips yet')).toBeInTheDocument();
  });

  it('opens a clip in the Non-Destructive Editor with timeline, audio mixer, crop presets, and captions', async () => {
    useStudioStore.setState({
      clips: [sampleClip],
    });
    render(<App />);
    fireEvent.click(screen.getByText('Valorant', { selector: 'strong' }));
    await waitFor(() => {
      expect(screen.getByText('Audio Mix', { selector: 'strong' })).toBeInTheDocument();
    });
    expect(screen.getByRole('slider', { name: 'Trim start' })).toBeInTheDocument();
    expect(screen.getByRole('slider', { name: 'Trim end' })).toBeInTheDocument();
    expect(screen.getByText('Discord 10 MB')).toBeInTheDocument();
    expect(screen.getByText('Vertical (Center)')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Generate/i })).toBeInTheDocument();
    expect(screen.getByRole('combobox', { name: 'Audio track for captions' })).toBeInTheDocument();
    expect(screen.queryByLabelText('Caption font')).toBeNull();
    expect(screen.queryByLabelText('Caption engine')).toBeNull();
    fireEvent.click(screen.getByText('Advanced'));
    fireEvent.click(screen.getByRole('combobox', { name: 'Caption model' }));
    fireEvent.click(screen.getByRole('option', { name: 'Parakeet · Most accurate' }));
    expect(screen.getByText('25 languages')).toBeInTheDocument();
    expect(screen.getByText(/Download & generate · 465 MB/i)).toBeInTheDocument();
  });

  it('holds new thumbnail work while a game is in front and resumes on return', async () => {
    const inGame = { game_in_foreground: true, pid: 42, clips_saved: 1 } as NonNullable<
      ReturnType<typeof useStudioStore.getState>['daemonStatus']
    >;
    useStudioStore.setState({
      clips: [{ ...sampleClip, id: 'in-game-thumbnail' }],
      daemonStatus: inGame,
    });
    const thumbnail = vi.spyOn(api, 'clipThumbnail').mockResolvedValue('in-game.jpg');
    const view = render(<App />);
    try {
      const share = await screen.findByRole('button', { name: /^Quick Share / });
      expect(share).toHaveAttribute('aria-haspopup', 'dialog');
      expect(share.textContent).toBe('');
      expect(share.querySelector('svg')).toBeInTheDocument();
      expect(share).toHaveClass('icon-button');
      expect(share.parentElement).toBe(
        screen.getByRole('button', { name: 'Favorite clip' }).parentElement,
      );
      expect(
        share.closest('.selectable-card')?.querySelector('.thumb-action.share-action'),
      ).toBeNull();
      expect(thumbnail).not.toHaveBeenCalled();
      act(() =>
        useStudioStore.setState({ daemonStatus: { ...inGame, game_in_foreground: false } }),
      );
      await waitFor(() => expect(thumbnail).toHaveBeenCalledOnce());
    } finally {
      thumbnail.mockRestore();
      view.unmount();
    }
  });

  it('drops library previews while hidden and restores cached thumbnails on return', async () => {
    useStudioStore.setState({ clips: [{ ...sampleClip, id: 'hidden-preview' }] });
    const thumbnail = vi.spyOn(api, 'clipThumbnail').mockResolvedValue('cached.jpg');
    const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
    const view = render(<App />);
    const poster = () => view.container.querySelector('img[src*="cached.jpg"]');
    try {
      await waitFor(() => expect(poster()).toBeInTheDocument());
      hidden.mockReturnValue(true);
      fireEvent(document, new Event('visibilitychange'));
      expect(poster()).toBeNull();
      hidden.mockReturnValue(false);
      fireEvent(document, new Event('visibilitychange'));
      expect(poster()).toBeInTheDocument();
      expect(thumbnail).toHaveBeenCalledOnce();
    } finally {
      hidden.mockRestore();
      thumbnail.mockRestore();
      view.unmount();
    }
  });

  describe('Windows tray visibility', () => {
    function mountWindow(visible: boolean | Promise<boolean>, withClip = false) {
      const previous = useStudioStore.getState();
      const refreshDaemon = vi.fn().mockResolvedValue(undefined);
      const refreshLibrary = vi.fn().mockResolvedValue(undefined);
      useStudioStore.setState({
        appInfo: { platform: 'windows' } as NonNullable<typeof previous.appInfo>,
        daemonConnected: true,
        refreshDaemon,
        refreshLibrary,
        clips: withClip ? [{ ...sampleClip, id: 'tray-preview' }] : [],
      });
      const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
      mockConvertFileSrc('windows');
      vi.mocked(listen).mockClear();
      mockCommands({
        'plugin:window|is_visible': () => visible,
        'plugin:window|is_minimized': () => false,
        'plugin:window|is_maximized': () => false,
        'plugin:window|is_fullscreen': () => false,
      });
      const view = render(<App />);
      const send = (event: string, payload: unknown) => {
        const callback = vi.mocked(listen).mock.calls.find(([name]) => name === event)?.[1];
        if (!callback) throw new Error(`Missing listener for ${event}`);
        act(() => callback({ id: 1, event, payload }));
      };
      const dispose = async () => {
        view.unmount();
        hidden.mockRestore();
        useStudioStore.setState(previous);
        vi.useRealTimers();
        await resetTauriMock();
      };
      return { view, send, dispose, refreshDaemon, refreshLibrary };
    }

    it('pauses media and defers library work when the tray hides a visible WebView', async () => {
      const thumbnail = vi.spyOn(api, 'clipThumbnail').mockResolvedValue('tray.jpg');
      const { view, send, dispose, refreshDaemon, refreshLibrary } = mountWindow(true, true);
      const poster = () => view.container.querySelector('img[src*="tray.jpg"]');
      const video = document.createElement('video');
      Object.defineProperty(video, 'paused', { value: false });
      const pause = vi.spyOn(video, 'pause').mockImplementation(() => {});
      document.body.append(video);
      try {
        await waitFor(() => expect(poster()).toBeInTheDocument());
        fireEvent.blur(window);
        expect(pause).not.toHaveBeenCalled();
        send('studio-window-hidden', true);
        fireEvent(document, new Event('visibilitychange'));
        send('clips-updated', null);
        expect(poster()).toBeNull();
        expect(pause).toHaveBeenCalledOnce();
        expect(refreshLibrary).not.toHaveBeenCalled();
        send('studio-window-hidden', false);
        fireEvent.focus(window);
        expect(refreshLibrary).toHaveBeenCalledOnce();
        expect(refreshDaemon).toHaveBeenCalledOnce();
        expect(poster()).toBeInTheDocument();
        expect(thumbnail).toHaveBeenCalledOnce();
      } finally {
        video.remove();
        thumbnail.mockRestore();
        await dispose();
      }
    });

    it('defers polling at login until the hidden window is reopened', async () => {
      vi.useFakeTimers();
      const { dispose, refreshDaemon, refreshLibrary } = mountWindow(false);
      try {
        await act(async () => {
          await vi.advanceTimersByTimeAsync(2500);
        });
        expect(useStudioStore.getState().windowHidden).toBe(true);
        expect(refreshDaemon).not.toHaveBeenCalled();
        fireEvent.focus(window);
        expect(refreshDaemon).toHaveBeenCalledOnce();
        expect(refreshLibrary).toHaveBeenCalledOnce();
        await act(async () => {
          await vi.advanceTimersByTimeAsync(1000);
        });
        expect(refreshDaemon).toHaveBeenCalledTimes(2);
      } finally {
        await dispose();
      }
    });

    it('keeps the latest window event when the startup visibility check is slow', async () => {
      let resolve!: (visible: boolean) => void;
      const { send, dispose } = mountWindow(
        new Promise<boolean>((done) => {
          resolve = done;
        }),
      );
      try {
        await act(async () => {});
        send('studio-window-hidden', false);
        await act(async () => resolve(false));
        expect(useStudioStore.getState().windowHidden).toBe(false);
      } finally {
        await dispose();
      }
    });
  });

  it('cancels just the Discord copy and allows retry even during a library refresh', async () => {
    const previous = useStudioStore.getState();
    const refreshLibrary = vi.fn(() => new Promise<void>(() => {}));
    const pushToast = vi.fn();
    useStudioStore.setState({ clips: [sampleClip], refreshLibrary, pushToast });
    mockConvertFileSrc('windows');
    mockCommands({
      get_clip_edit: () => null,
      list_bookmarks: () => [],
      list_custom_caption_fonts: () => [],
      get_transcript: () => null,
      clip_thumbnail: () => null,
      set_auto_update_busy: () => null,
    });
    const view = render(<App />);
    const path = vi.spyOn(api, 'discordCopyPath');
    const revision = vi.spyOn(api, 'clipboardRevision').mockResolvedValue(14);
    const jobs = vi.spyOn(api, 'listExportJobs').mockResolvedValue([]);
    const copy = vi.spyOn(api, 'copyFileToClipboard');
    const encode = vi.spyOn(api, 'enqueueAndRunExport');
    const cancel = vi.spyOn(api, 'cancelExport');
    try {
      fireEvent.click(screen.getByText('Valorant', { selector: 'strong' }));
      await screen.findByText('Discord 10 MB');
      const actions = within(view.container.querySelector<HTMLElement>('.editor-export-footer')!);
      await waitFor(() =>
        expect(actions.getByRole('button', { name: 'Copy for Discord' })).toBeEnabled(),
      );
      path.mockResolvedValue('C:/Discord.mp4');
      copy.mockRejectedValueOnce(new Error('Busy clipboard')).mockResolvedValue(undefined);
      let stop!: () => void;
      encode
        .mockImplementationOnce(
          () =>
            new Promise((_, reject) => {
              stop = () => reject('Canceled.');
            }),
        )
        .mockResolvedValueOnce({
          id: 'job2',
          clip_id: sampleClip.id,
          preset: 'discord_10mb',
          output_path: 'C:/Discord.mp4',
          status: 'completed',
          progress_pct: 100,
          created_at: 1,
          updated_at: 2,
          error_message: null,
        });
      cancel.mockImplementation(async () => {
        stop();
        return true;
      });
      fireEvent.click(screen.getByText('Discord 10 MB'));
      fireEvent.click(actions.getByRole('button', { name: 'Copy for Discord' }));
      fireEvent.click(await actions.findByRole('button', { name: 'Cancel export' }));
      await waitFor(() =>
        expect(actions.getByRole('button', { name: 'Export Clip' })).toBeEnabled(),
      );
      expect(cancel).toHaveBeenCalledWith(encode.mock.calls[0][0]);
      expect(copy).not.toHaveBeenCalled();
      expect(jobs).not.toHaveBeenCalled();
      expect(refreshLibrary).not.toHaveBeenCalled();
      fireEvent.click(actions.getByRole('button', { name: 'Copy for Discord' }));
      await waitFor(() => expect(copy).toHaveBeenCalledWith('C:/Discord.mp4', 14));
      fireEvent.click(await actions.findByRole('button', { name: 'Retry clipboard copy' }));
      await waitFor(() => expect(copy).toHaveBeenCalledTimes(2));
      expect(encode).toHaveBeenCalledTimes(2);
      expect(encode.mock.calls[1][0]).not.toBe(encode.mock.calls[0][0]);
      expect(actions.getByRole('button', { name: 'Export Clip' })).toBeEnabled();
    } finally {
      for (const spy of [path, copy, encode, cancel, revision, jobs]) spy.mockRestore();
      view.unmount();
      await resetTauriMock();
      Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
      useStudioStore.setState(previous, true);
    }
  });

  it('switches to Settings and displays HDR, tray, cache, editable hotkeys, backup buttons, and updates card', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Settings' })).toBeInTheDocument();
    });

    expect(screen.getByText('HDR display color')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /commands & shortcuts|facecam ↓/i })).toBeNull();
    expect(screen.queryByText('All changes saved')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Commands' }));
    expect(screen.getByText('Alt+F10')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Storage' }));
    expect(screen.getByText('Replay cache')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'App' }));
    expect(screen.getByText('Keep running in system tray when closed')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Save backup/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Restore from backup/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Check for Updates/i })).toBeInTheDocument();
  });

  it('reflects connected daemon status and GPU probe in Live Buffer view', async () => {
    useStudioStore.setState({
      activeView: 'live',
      daemonConnected: true,
      daemonStatus: {
        protocol_version: 1,
        daemon_version: '0.1.0',
        pid: 4242,
        platform: 'windows',
        uptime_secs: 18,
        state: 'buffering',
        active_game: 'Counter-Strike 2',
        capture_target: { kind: 'active_game_or_display' },
        privacy_mode_active: false,
        buffer: {
          mode: 'ram_only',
          buffered_secs: 12.5,
          target_secs: 120,
          memory_bytes: 0,
          disk_bytes: 0,
        },
        health: {
          dropped_frames: 0,
          avg_fps: 60,
          encoder_load_pct: null,
          active_encoder: 'nvenc',
          active_codec: 'hevc',
          on_battery: false,
          sleep_guard_active: false,
          silent_mic_warning: false,
        },
        gpu: {
          adapter_name: 'NVIDIA RTX 4080',
          available_backends: ['nvenc'],
          supported_codecs: ['hevc', 'h264', 'av1'],
          software_fallback_only: false,
        },
        competing_recorders: [],
      },
    });

    render(<App />);
    await waitFor(() => {
      expect(screen.getByText(/Counter-Strike 2/)).toBeInTheDocument();
    });
    expect(screen.getByText(/NVIDIA RTX 4080/)).toHaveTextContent('NVENC');
    expect(screen.getByRole('button', { name: 'Start recording' })).toBeEnabled();
    expect(screen.queryByRole('button', { name: /commands & shortcuts|^facecam/i })).toBeNull();
    expect(screen.queryByText('Save what just happened')).toBeNull();
    expect(screen.queryByText('Record from now until you stop')).toBeNull();
    expect(screen.getByRole('button', { name: 'Save last 12s' })).toBeEnabled();
    expect(screen.getByRole('progressbar', { name: 'Available replay' })).toHaveAttribute(
      'value',
      '12.5',
    );

    const status = useStudioStore.getState().daemonStatus!;
    act(() =>
      useStudioStore.setState({
        daemonStatus: { ...status, health: { ...status.health, capture_color: 'hdr_to_sdr' } },
      }),
    );
    expect(screen.getByText(/Counter-Strike 2/)).toHaveTextContent('HDR → SDR');
    act(() =>
      useStudioStore.setState({
        daemonStatus: {
          ...status,
          health: { ...status.health, capture_color: null, capture_retrying: true },
        },
      }),
    );
    expect(screen.getByText(/Counter-Strike 2/)).not.toHaveTextContent('HDR → SDR');
    expect(screen.getByText(/Capture unavailable/)).toBeInTheDocument();
    expect(screen.getByText(/NVIDIA RTX 4080/)).toHaveTextContent('Idle');
    act(() =>
      useStudioStore.setState({
        daemonStatus: {
          ...status,
          state: 'idle',
          capture_target: { kind: 'monitor', id: 'screen-2', name: 'Screen 2' },
          replay_pause: 'Waiting for the selected display',
          health: { ...status.health, display_missing: true },
        },
      }),
    );
    expect(screen.getByText(/Reconnect the selected display/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Start recording' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Main screen' })).toBeEnabled();
  });

  it('shows macOS Post-Update TCC re-grant modal when recommended', async () => {
    useStudioStore.setState({
      macPermissions: {
        screen_recording: 'denied_or_stale',
        system_audio: 'denied_or_stale',
        microphone: 'granted',
        post_update_regrant_recommended: true,
        screen_settings_url:
          'x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture',
        audio_settings_url:
          'x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture',
        mic_settings_url:
          'x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone',
      },
    });
    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('macOS Permissions Needed')).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: /Input Monitoring/i })).toBeInTheDocument();
  });

  it('supports Zoom 16:9 slider, removable middle-cut blocks, and Replace Original confirmation in Editor', async () => {
    useStudioStore.setState({
      activeView: 'editor',
      selectedClipId: sampleClip.id,
      clips: [sampleClip],
    });
    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('Zoom')).toBeInTheDocument();
    });
    expect(screen.queryByLabelText('Caption font')).toBeNull();
    expect(screen.getByRole('button', { name: /generate/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Export Clip/i })).toBeInTheDocument();
    fireEvent.click(screen.getByText('Zoom'));
    expect(screen.getByText(/Zoom Level/i)).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Cut 2\.5s/i }));
    expect(screen.getByRole('button', { name: 'Remove cut 1' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Remove cut 1' }));
    expect(screen.queryByRole('button', { name: 'Remove cut 1' })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Clip options' }));
    fireEvent.click(screen.getByRole('menuitem', { name: /Trim File/i }));
    expect(screen.getByText('Trim the original file?')).toBeInTheDocument();
  });

  it('offers bulk Delete when selecting multiple clips in Library', async () => {
    useStudioStore.setState({
      clips: [sampleClip, { ...sampleClip, id: 'clip-2', game_name: 'CS2' }],
    });
    render(<App />);
    expect(screen.queryByLabelText('Select Valorant')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Select' }));
    fireEvent.click(screen.getByLabelText('Select Valorant'));
    fireEvent.click(screen.getByLabelText('Select CS2'));
    await waitFor(() => {
      expect(screen.getByText('2 selected')).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: /Delete \(2\)/i })).toBeInTheDocument();
  });

  it('opens fine-grained Filters panel in Library for game, format, sort, and grouping', async () => {
    useStudioStore.setState({
      clips: [
        sampleClip,
        {
          ...sampleClip,
          id: 'clip-vert',
          game_name: 'CS2',
          width: 1440,
          height: 2560,
          duration_ms: 45_000,
        },
      ],
    });
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: /Filters/i }));
    expect(screen.getByRole('combobox', { name: 'Filter by game' })).toBeInTheDocument();
    expect(screen.getByRole('combobox', { name: 'Group clips by' })).toBeInTheDocument();
    expect(screen.getByRole('combobox', { name: 'Filter by format' })).toBeInTheDocument();

    // Filter to Vertical clips only -> CS2 stays, Valorant hidden
    fireEvent.click(screen.getByRole('combobox', { name: 'Filter by format' }));
    fireEvent.click(screen.getByRole('option', { name: 'Vertical' }));
    expect(screen.getByText('CS2', { selector: 'strong' })).toBeInTheDocument();
    expect(screen.queryByText('Valorant', { selector: 'strong' })).not.toBeInTheDocument();

    // Clear all restores both clips
    fireEvent.click(screen.getByRole('button', { name: 'Clear all' }));
    expect(screen.getByText('Valorant', { selector: 'strong' })).toBeInTheDocument();
    expect(screen.getByText('CS2', { selector: 'strong' })).toBeInTheDocument();
  });

  it('requires confirmation before emptying Trash and distinguishes unmatched library search', async () => {
    useStudioStore.setState({
      clips: [sampleClip],
      trashedClips: [{ ...sampleClip, id: 'clip-trash', deleted_at: 1795723200 }],
    });
    render(<App />);
    const search = screen.getByLabelText('Search clips, bookmarks, and captions');
    fireEvent.change(search, { target: { value: 'zzzz-unmatched' } });
    expect(screen.getByText('No clips match')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Recently Deleted' }));
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /Delete All Now/i })).toBeInTheDocument();
    });
    fireEvent.click(screen.getByRole('button', { name: /Delete All Now/i }));
    expect(screen.getByText(/Delete 1 clip for good\?/i)).toBeInTheDocument();
  });

  it('shows collections in the sidebar and opens one with rename and delete', async () => {
    useStudioStore.setState({
      clips: [sampleClip],
      collections: [{ id: 'col-1', name: 'Best Plays', created_at: 1795723200, clip_count: 1 }],
    });
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: 'Best Plays' }));
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Best Plays' })).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: /Rename/ })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    expect(screen.getByText(/Only the collection goes away/)).toBeInTheDocument();
  });

  it('offers the voice phrase and voice chat app separation in Settings', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    fireEvent.click(screen.getByRole('button', { name: 'Commands' }));
    await waitFor(() => {
      expect(screen.getByText('Voice activation')).toBeInTheDocument();
    });
    fireEvent.click(screen.getByRole('button', { name: 'Audio & camera' }));
    expect(screen.getByLabelText('Voice chat apps (separate track)')).toBeInTheDocument();
  });

  it('collapses right-hand inspector modules independently while keeping timeline visible and displays separated audio tracks', async () => {
    window.localStorage.removeItem('truongclips.editor.collapsed.v1');
    const multiTrackClip = {
      ...sampleClip,
      id: 'clip-5tracks',
      tracks_json: JSON.stringify([
        {
          index: 0,
          role: 'mix',
          label: 'All Audio',
          codec: 'aac',
          sample_rate_hz: 48000,
          channels: 2,
        },
        {
          index: 1,
          role: 'game',
          label: 'Game Audio',
          codec: 'aac',
          sample_rate_hz: 48000,
          channels: 2,
        },
        {
          index: 2,
          role: 'voice',
          label: 'Voice Chat',
          codec: 'aac',
          sample_rate_hz: 48000,
          channels: 2,
        },
        {
          index: 3,
          role: 'system_other',
          label: 'System Audio',
          codec: 'aac',
          sample_rate_hz: 48000,
          channels: 2,
        },
        {
          index: 4,
          role: 'mic',
          label: 'Microphone',
          codec: 'aac',
          sample_rate_hz: 48000,
          channels: 2,
        },
      ]),
    };
    useStudioStore.setState({
      activeView: 'editor',
      selectedClipId: multiTrackClip.id,
      clips: [multiTrackClip],
    });
    render(<App />);
    await waitFor(() => {
      expect(screen.getByLabelText('Game Audio volume')).toBeInTheDocument();
    });
    expect(screen.getByLabelText('Voice Chat volume')).toBeInTheDocument();
    expect(screen.getByLabelText('System Audio volume')).toBeInTheDocument();
    expect(screen.getByLabelText('Microphone volume')).toBeInTheDocument();

    // Collapse Audio Mix -> sliders hide while the left-hand Timeline stays visible
    const audioToggle = screen.getByRole('button', { name: /Audio Mix/i });
    expect(audioToggle).toHaveAttribute('aria-expanded', 'true');
    fireEvent.click(audioToggle);
    expect(audioToggle).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByLabelText('Voice Chat volume')).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Cut 2\.5s/i })).toBeInTheDocument();

    // Expand Audio Mix back
    fireEvent.click(audioToggle);
    expect(audioToggle).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByLabelText('Voice Chat volume')).toBeInTheDocument();
  });

  it('supports inline clip renaming with app pill and shows accurate sidebar recorder & mic status', async () => {
    useStudioStore.setState({
      activeView: 'library',
      clips: [sampleClip],
      daemonConnected: true,
      daemonStatus: {
        protocol_version: 1,
        daemon_version: '0.1.175',
        pid: 1234,
        platform: 'windows',
        uptime_secs: 60,
        state: 'idle',
        replay_enabled: false,
        active_game: null,
        capture_target: { kind: 'active_game_or_display' },
        privacy_mode_active: true,
        buffer: {
          mode: 'crash_safe_disk',
          buffered_secs: 0,
          target_secs: 120,
          memory_bytes: 0,
          disk_bytes: 0,
        },
        gpu: {
          adapter_name: 'RTX',
          available_backends: ['nvenc'],
          supported_codecs: ['h264'],
          software_fallback_only: false,
        },
        health: {
          avg_fps: 60,
          dropped_frames: 0,
          encoder_load_pct: null,
          active_encoder: null,
          active_codec: null,
          silent_mic_warning: false,
          on_battery: false,
          sleep_guard_active: false,
        },
        competing_recorders: [],
      },
    });
    const { container } = render(<App />);

    // Bottom-left status card shows gray dot (not green) when Instant Replay is Off, plus Mic Muted
    const dots = container.querySelectorAll('.sidebar-resources .ws-dot');
    expect(dots[0]?.classList.contains('is-off')).toBe(true);
    expect(dots[0]?.classList.contains('is-connected')).toBe(false);
    expect(screen.getByText('Mic')).toBeInTheDocument();
    expect(screen.getByText('Muted')).toBeInTheDocument();

    // Rename clip inline from Library card -> shows custom title + source app pill
    expect(screen.getByRole('button', { name: 'Edit Valorant' })).toBeInTheDocument();
    expect(screen.queryByLabelText('Move to Recently Deleted')).toBeNull();
    fireEvent.contextMenu(screen.getByText('Valorant', { selector: 'strong' }));
    expect(screen.getByRole('menuitem', { name: 'Move to Recently Deleted' })).toBeInTheDocument();
    fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' });
    fireEvent.click(screen.getByRole('button', { name: 'More options for Valorant' }));
    fireEvent.click(screen.getByRole('menuitem', { name: 'Rename' }));
    const input = screen.getByLabelText('Clip name');
    fireEvent.change(input, { target: { value: 'Clutch Ace' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => {
      expect(screen.getByText('Clutch Ace')).toBeInTheDocument();
    });
    expect(screen.getByText('Valorant')).toBeInTheDocument();

    // All three sidebar status labels align flush left with dots in .resource-status on the right
    const leftLabels = Array.from(
      container.querySelectorAll('.sidebar-resources .resource-row > span:first-child'),
    ).map((el) => el.textContent?.trim());
    expect(leftLabels).toEqual(['Recorder', 'Replay', 'Mic']);
    expect(container.querySelectorAll('.sidebar-resources .resource-status .ws-dot').length).toBe(
      2,
    );
  });

  it('uses simplified audio labels, omits Live Preview badge, and tracks New clip badges until seen', async () => {
    // 1. Editor audio labels & no Live Preview badge
    useStudioStore.setState({
      activeView: 'editor',
      selectedClipId: sampleClip.id,
      clips: [sampleClip],
    });
    const { unmount } = render(<App />);
    await waitFor(() => {
      expect(screen.getByText('Lower game volume when speaking')).toBeInTheDocument();
    });
    expect(screen.getByText('Normalize audio')).toBeInTheDocument();
    expect(screen.queryByText('Live Preview')).not.toBeInTheDocument();
    expect(screen.queryByText(/LUFS/i)).not.toBeInTheDocument();
    unmount();

    // 2. New clip indicator: clip saved after watermark shows New badge on sidebar while away,
    // shows New badge on clip card when visiting Clips, and clears once seen & navigated away.
    const newerClip = {
      ...sampleClip,
      id: 'clip-new-2',
      game_name: 'Apex Legends',
      created_at: sampleClip.created_at + 120,
    };
    window.localStorage.setItem(
      'truongclips.clips.seen.v1',
      JSON.stringify({ lastSeenCreatedAt: sampleClip.created_at, seenIds: [sampleClip.id] }),
    );
    useStudioStore.setState({
      activeView: 'settings',
      clips: [newerClip, sampleClip],
      unseenClipIds: [newerClip.id],
      highlightedNewClipIds: [newerClip.id],
    });
    render(<App />);
    expect(screen.getByLabelText('1 new clip')).toBeInTheDocument();

    // Opening Clips shows the New badge on the card and marks it seen (clearing the sidebar pill)
    fireEvent.click(screen.getByRole('button', { name: /Clips/i }));
    await waitFor(() => {
      expect(screen.getByText('Apex Legends', { selector: 'strong' })).toBeInTheDocument();
    });
    expect(screen.getByText('New', { selector: '.clip-new-badge' })).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.queryByLabelText('1 new clip')).not.toBeInTheDocument();
    });

    // Switching away and returning to Clips clears the card New badge because all new clips were seen
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    fireEvent.click(screen.getByRole('button', { name: /Clips/i }));
    await waitFor(() => {
      expect(screen.getByText('Apex Legends', { selector: 'strong' })).toBeInTheDocument();
    });
    expect(screen.queryByText('New', { selector: '.clip-new-badge' })).not.toBeInTheDocument();
  });
});
