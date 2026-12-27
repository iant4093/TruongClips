import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { MicrophonePicker } from '../src/components/MicrophonePicker';
import { useStudioStore } from '../src/store/useStudioStore';
import type { AppConfig, DaemonStatus } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

const inputs = [
  { id: '1', name: 'Headset', is_default: false, is_input: true, is_bluetooth_hfp: false },
  { id: '2', name: 'Webcam', is_default: true, is_input: true, is_bluetooth_hfp: false },
];

afterEach(async () => {
  cleanup();
  useStudioStore.setState(useStudioStore.getInitialState(), true);
  await resetTauriMock();
});

it('shows the input in use when Windows changes the default', () => {
  const onChange = vi.fn();
  useStudioStore.setState({
    audioDevices: inputs,
    config: { audio: { mic_device_id: null } } as AppConfig,
    daemonStatus: { health: { active_mic_id: '1' } } as DaemonStatus,
  });
  render(<MicrophonePicker selection={null} onChange={onChange} />);
  expect(screen.getByRole('combobox')).toHaveTextContent('Automatic · Headset');
  expect(onChange).not.toHaveBeenCalled();
});

it('lets the user explicitly pick a reconnected mic without changing the preference', async () => {
  const onChange = vi.fn();
  const calls = mockCommands({ retry_microphone: () => undefined });
  const refreshDaemon = vi.fn().mockResolvedValue(undefined);
  useStudioStore.setState({
    audioDevices: inputs,
    config: { audio: { mic_device_id: '1' } } as AppConfig,
    daemonStatus: { health: { active_mic_id: '2' } } as DaemonStatus,
    refreshDaemon,
  });
  render(<MicrophonePicker selection="1" onChange={onChange} />);
  const picker = screen.getByRole('combobox');
  expect(picker).toHaveTextContent('Webcam');
  expect(calls).toHaveLength(0);
  fireEvent.click(picker);
  fireEvent.click(screen.getByRole('option', { name: 'Headset' }));
  await waitFor(() => expect(refreshDaemon).toHaveBeenCalledOnce());
  expect(calls).toEqual([['retry_microphone', { deviceId: '1' }]]);
  expect(onChange).not.toHaveBeenCalled();
});
