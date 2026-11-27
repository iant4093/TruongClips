import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import App from '../src/App';
import { useStudioStore } from '../src/store/useStudioStore';

describe('TruongClips Studio Shell', () => {
  beforeEach(() => {
    useStudioStore.setState({
      activeView: 'library',
      daemonConnected: false,
      daemonStatus: null,
      daemonError: null,
      clips: [],
      toasts: [],
      hydrate: vi.fn().mockResolvedValue(undefined),
    });
  });

  it('renders Codex Dark shell with primary navigation and empty clip library', async () => {
    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('TruongClips')).toBeInTheDocument();
    });
    expect(screen.getByRole('heading', { name: 'Clip Library' })).toBeInTheDocument();
    expect(screen.getByText('No clips recorded yet')).toBeInTheDocument();
  });

  it('switches to Settings and displays default hotkeys and updates card', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: 'Settings' }));
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Settings' })).toBeInTheDocument();
    });
    expect(screen.getByText('Alt+F10')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Check for Updates/i })).toBeInTheDocument();
  });

  it('reflects connected daemon status in Live Buffer view', async () => {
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
        active_game: null,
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
        },
        gpu: {
          adapter_name: 'NVIDIA RTX 4080',
          available_backends: ['nvenc'],
          supported_codecs: ['hevc', 'h264', 'av1'],
          software_fallback_only: false,
        },
      },
    });

    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('PID 4242')).toBeInTheDocument();
    });
    expect(screen.getByText('NVIDIA RTX 4080')).toBeInTheDocument();
    expect(screen.getByText('Daemon Connected')).toBeInTheDocument();
  });
});
