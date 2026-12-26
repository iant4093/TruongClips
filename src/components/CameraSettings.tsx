import { useEffect, useRef, useState } from 'react';
import { Camera, RefreshCw } from 'lucide-react';
import type { CameraDevice, FacecamConfig, FacecamStatus } from '../types/ipc';
import * as api from '../lib/tauri';

const empty: FacecamConfig = { device: null, replay: false, recording: false };
export function cameraLabel(status?: FacecamStatus) {
  if (!status) return 'Camera status unknown';
  if (status.state === 'stopping') return 'Stopping camera…';
  if (status.state === 'unavailable') return 'Camera unavailable';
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
  retryBlocked,
  blocked,
  inSession,
}: {
  value?: FacecamConfig;
  status?: FacecamStatus;
  onChange: (v: FacecamConfig) => void;
  retry: () => void;
  retryBlocked?: boolean;
  blocked: boolean;
  inSession?: boolean;
}) {
  const [devices, setDevices] = useState<CameraDevice[] | null>(null);
  const [image, setImage] = useState('');
  const [message, setMessage] = useState('');
  const [busy, setBusy] = useState('');
  const seq = useRef(0);
  const active =
    status?.state === 'live' || status?.state === 'starting' || status?.state === 'stopping';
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
        setMessage('No cameras found. Check your connection and camera permissions.');
      else if (value.device && !list.some((d) => d.id === value.device?.id))
        setMessage('Camera disconnected. Reconnect it or choose another.');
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
      <div className="section-title row-between" id="settings-facecam">
        Facecam
        {(active || status?.state === 'unavailable') && (
          <span className={'badge ' + (active ? 'badge-ok' : 'badge-warn')}>
            {cameraLabel(status)}
            {status?.state === 'live' &&
              status.input_fps != null &&
              ' · ' + status.input_fps.toFixed(1) + ' fps'}
          </span>
        )}
      </div>
      <section className="card camera-settings">
        <div className="card-body stack-md">
          <div className="toggle-description">
            Saves a separate video you can move or hide in the editor and Quick Share.
          </div>
          <div className="camera-setup">
            <label className="settings-field">
              <select
                aria-label="Camera"
                disabled={disabled || !choices.length}
                value={value.device?.id ?? ''}
                onChange={(e) => {
                  const device = choices.find((d) => d.id === e.target.value);
                  onChange(device ? { ...value, device } : empty);
                }}
              >
                <option value="">
                  {choices.length ? 'Select a camera' : 'No camera selected'}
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
                  : 'Preview one frame without saving it'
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
          {status?.state === 'unavailable' && (!status.recording_ended || status.replay) && (
            <div className="row-between camera-error">
              <span>
                {retryBlocked
                  ? 'Save camera changes to use this device.'
                  : status.message || 'Check camera access.'}
              </span>
              <button
                type="button"
                className="button"
                onClick={retry}
                disabled={disabled || retryBlocked}
              >
                Retry
              </button>
            </div>
          )}
          {(['replay', 'recording'] as const).map((k) => (
            <label className="toggle-row" key={k}>
              <div>
                <div>{k === 'replay' ? 'Instant Replay' : 'Screen Recording'}</div>
                {k === 'replay' && (
                  <div className="toggle-description">
                    Keeps the camera on while buffering, even in the background.
                  </div>
                )}
              </div>
              <input
                className="toggle-switch"
                type="checkbox"
                disabled={disabled || !value.device}
                aria-label={k === 'replay' ? 'Instant Replay facecam' : 'Screen Recording facecam'}
                checked={value[k]}
                onChange={(e) => onChange({ ...value, [k]: e.target.checked })}
              />
            </label>
          ))}
          {inSession && (
            <div className="muted">
              {status?.recording_ended
                ? 'The camera track ended. Start a new recording to capture facecam again.'
                : 'Turning off or switching cameras ends this track. Earlier footage is kept.'}
            </div>
          )}
          {(value.replay || value.recording) && (
            <div className="muted">Muting the mic leaves the camera on.</div>
          )}
        </div>
      </section>
    </>
  );
}
