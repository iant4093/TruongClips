import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import { Dropdown } from './Dropdown';

export function MicrophonePicker({
  selection,
  onChange,
  hint = false,
}: {
  selection: string | null | undefined;
  onChange: (id: string | null) => void;
  hint?: boolean;
}) {
  const devices = useStudioStore((s) => s.audioDevices);
  const active = useStudioStore((s) => s.daemonStatus?.health?.active_mic_id);
  const saved = useStudioStore((s) => s.config?.audio?.mic_device_id);
  const mics = devices.filter((device) => device.is_input);
  const inUse = active && mics.find((mic) => mic.id === active);
  const automatic = !saved && active ? inUse : mics.find((mic) => mic.is_default);
  const fallback = saved && selection === saved && active && active !== saved;
  const choose = (next: string) => {
    if (fallback && next === saved) {
      // The preference hasn't changed. Explicitly reopen it even though
      // the original device is already selected in the saved config.
      void api
        .retryMicrophone(next)
        .then(() => useStudioStore.getState().refreshDaemon())
        .catch((err) => useStudioStore.getState().pushToast('error', String(err)));
      return;
    }
    onChange(next === '__default__' ? null : next);
  };
  return (
    <>
      <Dropdown
        label="Microphone"
        disabled={selection === undefined}
        value={fallback ? '__fallback__' : (selection ?? '__default__')}
        placeholder={
          fallback ? (inUse && inUse.name) || 'Replacement microphone' : 'Microphone unavailable'
        }
        options={[
          ['__default__', automatic ? `Automatic · ${automatic.name}` : 'Automatic'] as const,
          ...mics.map(
            (d) => [d.id, d.is_bluetooth_hfp ? `${d.name} (Bluetooth call mode)` : d.name] as const,
          ),
        ]}
        onChange={choose}
      />
      {fallback ? (
        <span className="muted">Your mic disconnected. Select it again to switch back.</span>
      ) : hint ? (
        <span className="muted">Keeps the same mic until you change it or disconnect it.</span>
      ) : null}
    </>
  );
}
