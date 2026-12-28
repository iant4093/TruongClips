import { mockConvertFileSrc } from '@tauri-apps/api/mocks';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useState } from 'react';
import { CameraSettings } from '../src/components/CameraSettings';
import { syncCamera } from '../src/components/Facecam';
import { QuickShareHost } from '../src/components/QuickShare';
import { defaultEdit, restoreEdit, shareTimeline } from '../src/lib/clipEdit';
import {
  cameraBox,
  cameraTrack,
  clipStorageBytes,
  canvasSize,
  cropBox,
  customCrop,
  defaultCamera,
  dragCrop,
  dragCamera,
  placeCamera,
  sizeCamera,
  drawCrop,
  moveCamera,
  ratioBox,
  restoreCameraEdit,
  whole,
} from '../src/lib/framing';
import { useStudioStore } from '../src/store/useStudioStore';
import type { AppConfig, ClipEditRecord, ClipRecord, FacecamConfig } from '../src/types/ipc';
import { mockCommands, resetTauriMock } from './tauriMock';

const hd = canvasSize(1920, 1080);
const box = { x: 130, y: 80, width: 800, height: 450 };
const track = {
  id: 'f61e18f1-f36f-4ef2-842d-f5a2fe30d1ac',
  offset_ms: 350,
  duration_ms: 5400,
  bytes: 76800,
};
const paired = {
  id: 'paired',
  game_name: 'Game',
  file_path: 'clean.mp4',
  duration_ms: 9000,
  width: 1920,
  height: 1080,
  tracks_json: '[]',
  file_size_bytes: 50000,
  is_hdr: true,
  health_json: JSON.stringify({ facecam: track }),
} as ClipRecord;
const saved = {
  trim_start_ms: 0,
  trim_end_ms: 9000,
  middle_cuts_json: '[{"start_ms":2500,"end_ms":4000}]',
  track_settings_json: JSON.stringify({
    ...defaultEdit(9000, []),
    facecam: { ...defaultCamera, mirror: true, sync_ms: -120 },
  }),
  crop_json: JSON.stringify(customCrop(box, hd)),
} as ClipEditRecord;
afterEach(async () => {
  await resetTauriMock();
  useStudioStore.setState(useStudioStore.getInitialState(), true);
});

it('keeps the existing centered, side and zoom crops aligned to source pixels', () => {
  expect(cropBox(whole, hd)).toEqual({ x: 0, y: 0, ...hd });
  expect(cropBox({ ...whole, preset: 'vertical9x16_left' }, hd)).toMatchObject({
    x: 0,
    width: 606,
  });
  expect(cropBox({ ...whole, preset: 'vertical9x16_center' }, hd)).toMatchObject({
    x: 656,
    width: 606,
  });
  expect(cropBox({ ...whole, preset: 'vertical9x16_right' }, hd)).toMatchObject({
    x: 1314,
    width: 606,
  });
  expect(cropBox({ ...whole, preset: 'zoom16x9', zoom: 2 }, hd)).toEqual({
    x: 480,
    y: 270,
    width: 960,
    height: 540,
  });
});
it('moves or resizes at every handle, respecting opposite anchors and the source edges', () => {
  for (const h of ['n', 's', 'e', 'w', 'nw', 'ne', 'sw', 'se', 'move'] as const) {
    const b = dragCrop(box, hd, h, 40, 30);
    expect(b.x).toBe(box.x + (h.includes('w') || h === 'move' ? 40 : 0));
    expect(b.y).toBe(box.y + (h.includes('n') || h === 'move' ? 30 : 0));
    expect(b.x + b.width).toBe(box.x + box.width + (h.includes('e') || h === 'move' ? 40 : 0));
    expect(b.y + b.height).toBe(box.y + box.height + (h.includes('s') || h === 'move' ? 30 : 0));
    for (const s of [hd, canvasSize(3841, 2161), canvasSize(768, 1366)]) {
      for (const ratio of [0, 16 / 9, 9 / 16, 4 / 3, 1, 4 / 5]) {
        const start = ratioBox(cropBox(customCrop(box, s), s), s, ratio);
        for (const d of [-5000, -23.91, 58.74, 5000]) {
          const out = dragCrop(start, s, h, d, -d, ratio);
          const { x, y, width, height } = out;
          if (
            x < 0 ||
            y < 0 ||
            width < 16 ||
            height < 16 ||
            x + width > s.width ||
            y + height > s.height ||
            Object.values(out).some((v) => v % 2 !== 0) ||
            (ratio && Math.abs(width - height * ratio) > 1.01 + ratio)
          ) {
            throw new Error(JSON.stringify({ s, h, d, ratio, start, out }));
          }
        }
      }
    }
  }
});
it('can cycle ratios without losing scale, or draw a new locked frame in any direction', () => {
  let b = box;
  for (const ratio of [9 / 16, 1, 4 / 5, 4 / 3, 16 / 9]) b = ratioBox(b, hd, ratio);
  expect(b.width).toBe(box.width);
  expect(b.height).toBe(box.height);
  for (const direction of [1, -1]) {
    for (const ratio of [9 / 16, 1, 4 / 5, 4 / 3, 16 / 9]) {
      for (const [x, y] of [
        [0, 0],
        [960, 540],
        [480, 270],
        [1920, 1080],
      ]) {
        const frame = drawCrop(hd, x, y, 500 * direction, 100 * -direction, ratio);
        expect(Math.abs(frame.width - frame.height * ratio)).toBeLessThanOrEqual(1.01 + ratio);
        expect(frame.x + frame.width).toBeLessThanOrEqual(hd.width);
        expect(frame.y + frame.height).toBeLessThanOrEqual(hd.height);
      }
    }
  }
});
it('persists a single custom frame and camera placement for all ranges and cuts', () => {
  const e = restoreEdit(saved, [], defaultEdit(9000, []));
  expect(cropBox(e.crop, hd)).toEqual(box);
  expect(e.facecam).toEqual({ ...defaultCamera, mirror: true, sync_ms: -120 });
  const t = shareTimeline(e, 9000);
  expect(t.firstLayerFrame(0, t.length, 3200, 3900)).toBeNull();
  expect(t.firstLayerFrame(0, t.length, 3300, 7200)).toBe(4040);
  expect(t.firstLayerFrame(0, 2500, 2500, 4500)).toBeNull();
  expect(t.firstLayerFrame(2500, 4200, -200, 4200)).toBe(4040);
  for (const [a, b] of [
    [100, 1200],
    [2400, 4800],
    [2500, t.length],
  ]) {
    expect(t.range(a, b)).toMatchObject({ crop: e.crop, facecam: e.facecam });
  }
  const old = restoreEdit(
    { ...saved, track_settings_json: '{}', crop_json: '{}' },
    [],
    defaultEdit(9000, []),
  );
  expect(old.facecam).toBeUndefined();
  expect(old.crop.preset).toBe('none');
});
it('bounds camera size, privacy and placement even in unusual custom frames', () => {
  expect(cameraTrack('{"facecam":')).toBeNull();
  expect(cameraTrack('{"facecam":{}}')).toBeNull();
  expect(cameraTrack(paired.health_json)).toEqual(track);
  expect(clipStorageBytes(paired)).toBe(paired.file_size_bytes + track.bytes);
  expect(clipStorageBytes({ ...paired, health_json: '{}' })).toBe(paired.file_size_bytes);
  expect(
    restoreCameraEdit({ x: 30, y: -8, visible: 'yes', width: 99, sync_ms: 99999 }),
  ).toMatchObject({ visible: false, x: 1, y: 0, width: 0.6, sync_ms: 2000 });
  for (const s of [hd, canvasSize(3200, 48), canvasSize(24, 1000)]) {
    const p = moveCamera({ ...defaultCamera, width: 0.6 }, s, -9000, 9000);
    const b = cameraBox(p, s);
    expect(b.x).toBe(0);
    expect(b.y + b.height).toBe(s.height);
    expect(b.width).toBeLessThanOrEqual(s.width);
    expect(b.height).toBeLessThanOrEqual(s.height);
  }
});
it('syncs on play, seek, rate changes and buffering and hides frames outside the recorded interval', () => {
  const game = document.createElement('video'),
    cam = document.createElement('video');
  let paused = true;
  const pause = vi.fn(() => {
    paused = true;
  });
  const play = vi.fn(async () => {
    paused = false;
  });
  Object.defineProperties(game, { paused: { value: false }, readyState: { value: 4 } });
  Object.defineProperties(cam, {
    play: { value: play },
    pause: { value: pause },
    paused: { get: () => paused },
    readyState: { value: 4 },
    duration: { value: 4 },
  });
  const unbind = syncCamera(game, cam, 350, 5400);
  expect(cam.style.visibility).toBe('hidden');
  game.currentTime = 1.5;
  game.playbackRate = 1.5;
  fireEvent.playing(game);
  expect(cam.style.visibility).toBe('visible');
  expect(cam.currentTime).toBeCloseTo(1.15);
  expect(cam.playbackRate).toBe(1.5);
  expect(play).toHaveBeenCalledOnce();
  fireEvent.waiting(game);
  expect(cam.paused).toBe(true);
  game.currentTime = 2;
  fireEvent.seeked(game);
  expect(cam.currentTime).toBeCloseTo(1.65);
  fireEvent.playing(game);
  expect(cam.paused).toBe(false);
  game.currentTime = 4.36;
  fireEvent.timeUpdate(game);
  expect(cam.style.visibility).toBe('hidden');
  expect(cam.paused).toBe(true);
  unbind();
  game.currentTime = 3;
  fireEvent.playing(game);
  expect(play).toHaveBeenCalledTimes(2);
  const off = syncCamera(game, cam, -250, 4000);
  expect(cam.currentTime).toBeCloseTo(3.25);
  off();
  expect(cam.paused).toBe(true);
});
it('only discovers a camera on request, never selects by default and separates both switches', async () => {
  const device = { id: 'saved-video', name: 'USB Camera' };
  const calls = mockCommands({ list_cameras: () => [device] });
  function Settings() {
    const [value, setValue] = useState<FacecamConfig>();
    return <CameraSettings value={value} onChange={setValue} blocked={false} retry={() => {}} />;
  }
  render(<Settings />);
  const replay = screen.getByRole('checkbox', { name: /Instant Replay facecam/ });
  const record = screen.getByRole('checkbox', { name: /Screen Recording facecam/ });
  expect(replay).toBeDisabled();
  expect(record).toBeDisabled();
  expect(calls).toHaveLength(0);
  fireEvent.click(screen.getByRole('button', { name: 'Find cameras' }));
  await screen.findByRole('option', { name: device.name });
  const select = screen.getByLabelText('Camera');
  expect(select).toHaveValue('');
  fireEvent.change(select, { target: { value: device.id } });
  expect(replay).not.toBeChecked();
  expect(record).not.toBeChecked();
  fireEvent.click(record);
  expect(record).toBeChecked();
  expect(replay).not.toBeChecked();
  fireEvent.click(replay);
  fireEvent.click(record);
  expect(replay).toBeChecked();
  expect(record).not.toBeChecked();
  fireEvent.change(select, { target: { value: '' } });
  expect(replay).not.toBeChecked();
  expect(record).not.toBeChecked();
  expect(calls.map((c) => c[0])).toEqual(['list_cameras']);
});
function renderPairedShare() {
  mockConvertFileSrc('windows');
  localStorage.clear();
  HTMLDialogElement.prototype.showModal = function () {
    this.open = true;
  };
  HTMLDialogElement.prototype.close = function () {
    this.open = false;
  };
  useStudioStore.setState({
    config: { export: { discord_default_target_mb: 10 } } as AppConfig,
    clips: [paired],
    shareClipId: paired.id,
    refreshLibrary: vi.fn().mockResolvedValue(undefined),
  });
  const calls = mockCommands({
    get_clip_edit: () => saved,
    facecam_source: () => ({ token: 'camera.mp4', revision: 'camera', stream: null }),
    discord_copy_path: () => '/exports/copy.mp4',
    clipboard_revision: () => 5,
    enqueue_and_run_export: () => ({ status: 'completed' }),
    copy_file_to_clipboard: () => {},
  });
  render(<QuickShareHost />);
  return calls;
}

it.each([true, false])(
  'shares the edited crop with a one-off camera visibility of %s',
  async (include) => {
    const calls = renderPairedShare();
    const checkbox = await screen.findByLabelText('Include facecam');
    expect(checkbox).toBeChecked();
    fireEvent.change(screen.getByLabelText('Facecam size'), { target: { value: '33' } });
    if (!include) fireEvent.click(checkbox);
    fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
    await waitFor(() => expect(calls.some(([c]) => c === 'copy_file_to_clipboard')).toBe(true));
    expect(calls.find(([c]) => c === 'enqueue_and_run_export')?.[1]).toMatchObject({
      clipId: paired.id,
      edit: {
        crop: customCrop(box, hd),
        facecam: { visible: include, width: 0.33, sync_ms: -120, mirror: true },
        middle_cuts: [{ start_ms: 2500, end_ms: 4000 }],
      },
    });
    expect(calls.some(([c]) => c === 'save_clip_edit')).toBe(false);
  },
);

it('places the camera on exact even crop pixels after the exporter rounds normalized coordinates', () => {
  for (const size of [
    hd,
    canvasSize(404, 720),
    canvasSize(1262, 664),
    canvasSize(3840, 2160),
    canvasSize(16, 16),
  ]) {
    const scaled = sizeCamera(defaultCamera, size, size.width * 0.27);
    const room = cameraBox(scaled, size);
    for (let x = 0; x <= size.width - room.width; x += 14) {
      const y = 2 * Math.floor(((size.height - room.height) * x) / (2 * size.width));
      const placed = placeCamera(scaled, size, x, y);
      const b = cameraBox(placed, size);
      expect([b.x, b.y]).toEqual([x, y]);
      const pixels = (scale: number, length: number) =>
        2 * Math.floor((Number(Math.fround(scale).toFixed(7)) * length) / 2);
      expect([
        pixels(placed.x, size.width - b.width),
        pixels(placed.y, size.height - b.height),
      ]).toEqual([x, y]);
    }
  }
});

it('keeps the opposite facecam corner fixed and the camera inside landscape, square and portrait crops', () => {
  for (const size of [
    hd,
    canvasSize(720, 720),
    canvasSize(404, 720),
    canvasSize(3100, 58),
    canvasSize(20, 720),
    canvasSize(16, 16),
  ]) {
    const start = { ...defaultCamera, x: 0.42, y: 0.57, mirror: true, sync_ms: -200 };
    const before = cameraBox(start, size);
    for (const handle of ['nw', 'ne', 'sw', 'se'] as const) {
      for (const delta of [-5000, -72, -2, 0, 2, 84, 9000]) {
        const result = dragCamera(start, size, handle, delta, delta / 2);
        const b = cameraBox(result, size);
        expect(result).toMatchObject({ visible: true, mirror: true, sync_ms: -200 });
        expect(result.width).toBeGreaterThanOrEqual(0.1);
        expect(result.width).toBeLessThanOrEqual(0.6);
        expect(b.x).toBeGreaterThanOrEqual(0);
        expect(b.y).toBeGreaterThanOrEqual(0);
        expect(b.x + b.width).toBeLessThanOrEqual(size.width);
        expect(b.y + b.height).toBeLessThanOrEqual(size.height);
        expect(Math.abs(b.height - (b.width * 9) / 16)).toBeLessThanOrEqual(1.6);
        expect(handle.endsWith('w') ? b.x + b.width : b.x).toBe(
          handle.endsWith('w') ? before.x + before.width : before.x,
        );
        expect(handle.startsWith('n') ? b.y + b.height : b.y).toBe(
          handle.startsWith('n') ? before.y + before.height : before.y,
        );
        if (!delta) expect(result).toEqual(start);
      }
    }
  }
});

it('uses the same rounding for a height-constrained camera as the saved seven-decimal filter values', () => {
  const p = {
    ...defaultCamera,
    x: 0.042528195488721804,
    y: 0.7847222222222222,
    width: 0.35436893203883496,
  };
  expect(cameraBox(p, canvasSize(3296, 730))).toEqual({ x: 90, y: 58, width: 1168, height: 656 });
});

it('can position a facecam precisely for one copy without changing the saved edit', async () => {
  const calls = renderPairedShare();
  const custom = await screen.findByRole('button', { name: 'Custom facecam position' });
  expect(screen.queryByRole('button', { name: 'Last 15s' })).toBeNull();
  fireEvent.click(custom);
  fireEvent.click(screen.getByText('Fine tune'));
  const input = (field: string) => screen.getByLabelText('Facecam ' + field);
  const set = (field: string, n: number) => {
    fireEvent.change(input(field), { target: { value: String(n) } });
    fireEvent.blur(input(field));
  };
  set('width', 320);
  set('left', 128);
  set('top', 84);
  expect(input('height')).toHaveValue(180);
  expect(await screen.findAllByRole('button', { name: /^Resize facecam / })).toHaveLength(4);
  fireEvent.keyDown(screen.getByRole('button', { name: 'Move facecam' }), {
    key: 'ArrowDown',
    shiftKey: true,
  });
  expect(input('top')).toHaveValue(104);
  fireEvent.keyDown(screen.getByRole('button', { name: 'Resize facecam bottom right' }), {
    key: 'ArrowRight',
  });
  expect(input('width')).toHaveValue(322);
  fireEvent.click(screen.getByRole('button', { name: 'Done positioning facecam' }));
  fireEvent.click(screen.getByText('Fine tune'));
  expect(screen.getByText('Fine tune').parentElement?.hasAttribute('open')).toBe(false);
  fireEvent.click(screen.getByRole('button', { name: 'Copy for Discord' }));
  await waitFor(() => expect(calls.some(([cmd]) => cmd === 'copy_file_to_clipboard')).toBe(true));
  const args = calls.find(([cmd]) => cmd === 'enqueue_and_run_export')?.[1] as {
    edit: ReturnType<typeof defaultEdit>;
  };
  expect(cameraBox(args.edit.facecam!, box)).toEqual({ x: 128, y: 104, width: 322, height: 182 });
  expect(args.edit.facecam).toMatchObject({ mirror: true, sync_ms: -120 });
  expect(calls.some(([c]) => c === 'save_clip_edit')).toBe(false);
});
