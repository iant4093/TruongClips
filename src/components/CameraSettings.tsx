import { useEffect, useRef, useState } from 'react';
import { Camera, RefreshCw, Video, VideoOff } from 'lucide-react';
import type { CameraDevice, FacecamConfig, FacecamStatus } from '../types/ipc';
import * as api from '../lib/tauri';

const empty: FacecamConfig = { device: null, replay: false, recording: false };
export function cameraLabel(status?: FacecamStatus) {
  if (status?.state === 'unavailable') return 'Camera unavailable';
  if (status?.state === 'starting') return 'Starting camera…';
  if (status?.state !== 'live') return 'Camera off';
  return status.replay && status.recording
    ? 'Live · Both modes'
    : status.recording
      ? 'Live · Recording'
      : 'Live · Replay';
}

export function CameraSettings({
  value = empty,
  status,
  onChange,
  retry,
  blocked,
  inSession,
}: {
  value?: FacecamConfig;
  status?: FacecamStatus;
  onChange: (v: FacecamConfig) => void;
  retry: () => void;
  blocked: boolean;
  inSession?: boolean;
}) {
  const [devices, setDevices] = useState<CameraDevice[] | null>(null);
  const [image, setImage] = useState('');
  const [message, setMessage] = useState('');
  const [busy, setBusy] = useState('');
  const seq = useRef(0);
  const active = status?.state === 'live' || status?.state === 'starting';
  const disabled = !!busy || blocked;
  const choices = [...(devices ?? [])];
  if (value.device && !choices.some((d) => d.id === value.device?.id))
    choices.unshift(value.device);
  useEffect(
    () => () => {
      seq.current++;
    },
    [],
  );
  useEffect(() => {
    if (!image) return;
    const timer = window.setTimeout(() => setImage(''), 20000);
    return () => {
      URL.revokeObjectURL(image);
      window.clearTimeout(timer);
    };
  }, [image]);
  useEffect(() => {
    setImage('');
    setMessage('');
  }, [value.device?.id, active]);
  async function find() {
    const id = ++seq.current;
    setBusy('find');
    setMessage('');
    setImage('');
    try {
      const list = await api.listCameras();
      if (seq.current !== id) return;
      setDevices(list);
      if (!list.length)
        setMessage('No cameras found. Connect a camera and check camera access, then try again.');
      else if (value.device && !list.some((d) => d.id === value.device?.id))
        setMessage('The saved camera is disconnected. Choose another camera or reconnect it.');
    } catch (e) {
      if (seq.current === id) setMessage(String(e));
    } finally {
      if (seq.current === id) setBusy('');
    }
  }
  async function test() {
    if (!value.device || active) return;
    const id = ++seq.current;
    setBusy('frame');
    setMessage('');
    setImage('');
    try {
      const bytes = await api.testCamera(value.device);
      if (seq.current === id)
        setImage(URL.createObjectURL(new Blob([bytes], { type: 'image/jpeg' })));
    } catch (e) {
      if (seq.current === id) setMessage(String(e));
    } finally {
      if (seq.current === id) setBusy('');
    }
  }
  return (
    <>
      <div className="section-title" id="settings-facecam">
        Facecam
      </div>
      <section className="card camera-settings">
        <div className="card-body stack-md">
          <div className="row-between">
            <span className="v2-wrap">
              {active ? <Video size={16} /> : <VideoOff size={16} />}{' '}
              <strong>Separate camera track</strong>
            </span>
            <span
              className={
                'badge ' +
                (active ? 'badge-ok' : status?.state === 'unavailable' ? 'badge-warn' : '')
              }
            >
              {cameraLabel(status)}
            </span>
          </div>
          <div className="toggle-description">
            Keep gameplay clean. A silent 640 × 360 camera track at 30 fps stays beside each clip.
            Move or hide it later in the editor and Quick Share.
          </div>
          <div className="camera-setup">
            <label className="settings-field">
              Camera
              <select
                aria-label="Facecam camera"
                disabled={disabled || !choices.length}
                value={value.device?.id ?? ''}
                onChange={(e) => {
                  const device = choices.find((d) => d.id === e.target.value);
                  onChange(device ? { ...value, device } : empty);
                }}
              >
                <option value="">
                  {choices.length ? 'Select a camera' : 'Find a camera to get started'}
                </option>
                {choices.map((d, i) => (
                  <option key={d.id} value={d.id}>
                    {d.name}
                    {choices.filter((c) => c.name === d.name).length > 1 ? ' · ' + (i + 1) : ''}
                  </option>
                ))}
              </select>
            </label>
            <button
              type="button"
              disabled={disabled}
              className="button"
              onClick={() => void find()}
            >
              <RefreshCw size={13} />
              {busy === 'find' ? 'Finding…' : 'Find cameras'}
            </button>
            <button
              type="button"
              className="button"
              disabled={disabled || !value.device || active}
              title={
                active
                  ? 'Stop facecam to test a different camera'
                  : 'Capture a single preview frame'
              }
              onClick={() => void test()}
            >
              <Camera size={14} />
              {busy === 'frame' ? 'Checking…' : 'Test frame'}
            </button>
          </div>
          {image && (
            <div className="camera-still">
              <img alt="Temporary camera preview" src={image} />
              <button type="button" className="button" onClick={() => setImage('')}>
                Hide preview
              </button>
            </div>
          )}
          {message && (
            <div className="camera-error" role="status">
              {message}
            </div>
          )}
          {status?.state === 'unavailable' && (
            <div className="row-between camera-error">
              <span>{status.message || 'Check camera access.'} Gameplay is still recorded.</span>
              <button type="button" className="button" onClick={retry} disabled={disabled}>
                Retry
              </button>
            </div>
          )}
          {(['replay', 'recording'] as const).map((k) => (
            <label className="toggle-row" key={k}>
              <div>
                <div>{k === 'replay' ? 'Instant Replay facecam' : 'Screen Recording facecam'}</div>
                <div className="toggle-description">
                  {k === 'replay'
                    ? 'Camera stays on while replay buffers, including in the background.'
                    : 'Include the camera while a standalone recording is running.'}
                </div>
              </div>
              <input
                className="toggle-switch"
                type="checkbox"
                disabled={disabled || !value.device}
                checked={value[k]}
                onChange={(e) => onChange({ ...value, [k]: e.target.checked })}
              />
            </label>
          ))}
          {inSession && (
            <div className="muted">
              Turning off or changing the camera ends this recording’s camera track. Earlier footage
              stays available. You can start another camera track on your next recording.
            </div>
          )}
          <div className="muted">
            Save Changes applies both switches. Mute Mic only affects audio. When recording pauses
            for a sensitive window, the camera pauses too. Test frame saves nothing.
          </div>
        </div>
      </section>
    </>
  );
}
