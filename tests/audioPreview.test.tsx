import { act, cleanup, fireEvent, renderHook } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useMultiTrackAudioPreview } from '../src/lib/audioPreview';
import { defaultEdit } from '../src/lib/clipEdit';
import * as api from '../src/lib/tauri';
import type { ClipTrackMeta } from '../src/types/ipc';

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it('stops all four tracks during a stall or seek and resumes once on the video clock', () => {
  vi.useFakeTimers();
  vi.spyOn(api, 'toAssetUrl').mockImplementation((s) => s);
  const video = document.createElement('video');
  const clock = { time: 1, ready: 2, seeking: false };
  Object.defineProperties(video, {
    paused: { value: false },
    readyState: { get: () => clock.ready },
    currentTime: { get: () => clock.time },
    seeking: { get: () => clock.seeking },
  });
  function fakeStem() {
    const audio = document.createElement('audio');
    let paused = true;
    let time = 0;
    const seek = vi.fn((v: number) => {
      time = v;
    });
    const play = vi.fn(async () => {
      paused = false;
    });
    Object.defineProperties(audio, {
      currentTime: { get: () => time, set: seek },
      readyState: { value: 4 },
      paused: { get: () => paused },
      play: { value: play },
      pause: {
        value: () => {
          paused = true;
        },
      },
      load: { value: vi.fn() },
    });
    return { audio, seek, play };
  }
  const nodes: ReturnType<typeof fakeStem>[] = [];
  vi.stubGlobal('Audio', function () {
    const node = fakeStem();
    nodes.push(node);
    return node.audio;
  });
  const tracks = ['mix', 'game', 'voice', 'system_other', 'mic'].map((role, index) => ({
    role,
    index,
    label: role,
  })) as ClipTrackMeta[];
  const edit = defaultEdit(60000, tracks);
  edit.tracks[2].muted = true;
  const options = {
    videoRef: { current: video },
    mountKey: 'a',
    suspended: false,
    stems: tracks.slice(1).map(({ index }) => ({ track_index: index, file_path: index + '.m4a' })),
    tracks: edit.tracks,
    ducking: edit.ducking,
    masterMuted: false,
    masterVolume: 1,
  };
  const { unmount } = renderHook(() => useMultiTrackAudioPreview(options));
  expect(nodes).toHaveLength(4);
  expect(video.muted).toBe(true);
  fireEvent.play(video);
  expect(nodes.every((n) => n.audio.paused)).toBe(true);
  clock.ready = 4;
  fireEvent.playing(video);
  for (const { audio, play, seek } of nodes) {
    expect(play).toHaveBeenCalledOnce();
    expect(seek).toHaveBeenCalledWith(1);
    expect(audio.paused).toBe(false);
    seek.mockClear();
  }
  clock.time = 1.1;
  fireEvent.loadedMetadata(nodes[0].audio);
  expect(nodes[0].seek).toHaveBeenCalledOnce();
  expect(nodes.slice(1).every((n) => n.seek.mock.calls.length === 0)).toBe(true);
  for (const node of nodes) node.seek.mockClear();
  clock.ready = 2;
  fireEvent.waiting(video);
  clock.time = 3;
  act(() => vi.advanceTimersByTime(2010));
  clock.seeking = true;
  fireEvent.seeking(video);
  clock.time = 18;
  fireEvent.loadedMetadata(nodes[3].audio);
  act(() => vi.advanceTimersByTime(480));
  clock.seeking = false;
  fireEvent.seeked(video);
  for (const { audio, play, seek } of nodes) {
    expect(audio.paused).toBe(true);
    expect(play).toHaveBeenCalledOnce();
    expect(seek).not.toHaveBeenCalled();
  }
  clock.ready = 4;
  fireEvent.playing(video);
  fireEvent.playing(video);
  for (const { play, seek } of nodes) {
    expect(play).toHaveBeenCalledTimes(2);
    expect(seek).toHaveBeenCalledExactlyOnceWith(18);
  }
  fireEvent.error(nodes[0].audio);
  fireEvent.playing(video);
  act(() => vi.advanceTimersByTime(1000));
  expect(nodes.every((n) => n.audio.paused && n.play.mock.calls.length === 2)).toBe(true);
  expect(video.muted).toBe(true);
  fireEvent.play(video);
  fireEvent.playing(video);
  expect(nodes.every((n) => n.play.mock.calls.length === 3)).toBe(true);
  unmount();
  expect(nodes.every((n) => n.audio.paused && !n.audio.hasAttribute('src'))).toBe(true);
  expect(vi.getTimerCount()).toBe(0);
});
