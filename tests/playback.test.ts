import { afterEach, expect, it, vi } from 'vitest';
import { indexCaptions } from '../src/lib/captionIndex';
import { defaultEdit } from '../src/lib/clipEdit';
import { discardDraft, readDraft, saveDraft, waitForWrites } from '../src/lib/editDrafts';
import { afterPlaybackSettles } from '../src/lib/playback';
import { PlaybackStats } from '../src/lib/playbackStats';
import { startScrub } from '../src/lib/scrub';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  await resetTauriMock();
  discardDraft('sample', 'revision');
});

function player() {
  const video = document.createElement('video');
  let seeking = false,
    paused = false,
    position = 0,
    drops = 0;
  const requests: number[] = [];
  const play = vi.fn(async () => {
    paused = false;
  });
  Object.defineProperties(video, {
    paused: { get: () => paused },
    seeking: { get: () => seeking },
    readyState: { get: () => 4 },
    duration: { value: 60 },
    currentTime: {
      get: () => position,
      set: (time: number) => {
        position = time;
        seeking = true;
        requests.push(time);
      },
    },
    pause: {
      value: () => {
        paused = true;
      },
    },
    play: { value: play },
    getVideoPlaybackQuality: { value: () => ({ droppedVideoFrames: drops }) },
  });
  const event = (name: string) => video.dispatchEvent(new Event(name));
  const done = () => {
    seeking = false;
    event('seeked');
  };
  return { video, requests, play, event, done, drop: () => drops++ };
}

it('coalesces the drag, retains the exact release and restores the previous transport state', () => {
  vi.useFakeTimers();
  const { video, play, requests, done } = player();
  const drag = startScrub(video, 0.01);
  expect(video.paused).toBe(true);
  drag.move(2.5);
  vi.advanceTimersByTime(40);
  for (let i = 0; i < 80; i++) {
    drag.move(3 + i / 4);
    vi.advanceTimersByTime(8);
  }
  expect(requests).toEqual([2.5]);
  done();
  vi.advanceTimersByTime(40);
  expect(requests).toEqual([2.5, 23]);
  drag.move(29.715);
  drag.finish(29.812);
  done();
  vi.advanceTimersByTime(200);
  expect(requests).toEqual([2.5, 23, 29.812]);
  expect(play).toHaveBeenCalledTimes(1);
  expect(video.dataset.scrubbing).toBeUndefined();
  video.pause();
  const click = startScrub(video, 18.34);
  click.finish(18.346);
  vi.advanceTimersByTime(150);
  expect(video.paused).toBe(true);
  expect(requests.slice(3)).toEqual([18.346]);
});

it('does not launch an old waveform scan during drag, buffering or after leaving', () => {
  vi.useFakeTimers();
  const { video, event, done } = player();
  const scan = vi.fn();
  const stop = afterPlaybackSettles(video, scan);
  vi.advanceTimersByTime(1100);
  event('waiting');
  vi.advanceTimersByTime(1400);
  event('playing');
  const drag = startScrub(video, 4);
  vi.advanceTimersByTime(2400);
  drag.finish(24);
  vi.advanceTimersByTime(1800);
  expect(scan).not.toHaveBeenCalled();
  done();
  vi.advanceTimersByTime(1200);
  expect(scan).toHaveBeenCalledTimes(1);
  event('playing');
  stop();
  afterPlaybackSettles(video, scan)();
  vi.advanceTimersByTime(1500);
  expect(scan).toHaveBeenCalledTimes(1);
});

it('keeps the longer seek window on paused clips even with prioritized reads', () => {
  vi.useFakeTimers();
  const { video } = player();
  video.pause();
  const scan = vi.fn();
  const stop = afterPlaybackSettles(video, scan, 'stream');
  vi.advanceTimersByTime(1199);
  expect(scan).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(scan).toHaveBeenCalledTimes(1);
  stop();
});

it('starts a prioritized waveform scan sooner only after playback settles', () => {
  vi.useFakeTimers();
  const { video, event, done } = player();
  const scan = vi.fn();
  const stop = afterPlaybackSettles(video, scan, 'stream');
  vi.advanceTimersByTime(400);
  event('waiting');
  vi.advanceTimersByTime(1500);
  event('playing');
  vi.advanceTimersByTime(300);
  video.currentTime = 18;
  event('seeking');
  vi.advanceTimersByTime(1500);
  done();
  vi.advanceTimersByTime(449);
  expect(scan).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(scan).toHaveBeenCalledTimes(1);
  stop();
});

it('distinguishes buffering, seeks and decoder drops from later gaps in video timestamps', () => {
  vi.useFakeTimers();
  const { video, drop, event } = player();
  const stats = new PlaybackStats(60);
  const detach = stats.attach(video);
  const frame = (mediaTime: number, presentedFrames: number) =>
    stats.frame({ mediaTime, presentedFrames }, video);
  frame(0, 1);
  drop();
  frame(0.35, 2);
  frame(0.367, 3);
  frame(1.512, 60);
  expect(stats.largestGapMs).toBe(0);
  drop();
  frame(1.528, 61);
  frame(2.6, 125);
  frame(2.895, 126);
  expect(stats.largestGapMs).toBe(295);
  expect(stats.gapAt).toBe(2.6);
  event('seeking');
  event('waiting');
  vi.advanceTimersByTime(300);
  event('playing');
  frame(32, 127);
  expect(stats.largestGapMs).toBe(295);
  expect(stats.waits).toBe(0);
  event('waiting');
  vi.advanceTimersByTime(143);
  event('playing');
  expect(stats.waits).toBe(1);
  expect(stats.longestWaitMs).toBe(143);
  detach();
});

it('keeps overlapping captions in original order across backward and forward seeks', () => {
  const segments = Array.from({ length: 3000 }, (_, i) => {
    const start_ms = (((3000 - i) * 71) % 3000) * 97;
    return { id: i, start_ms, end_ms: start_ms + 100 + (i % 40) * 20, text: String(i) };
  });
  const at = indexCaptions(segments);
  for (const ms of [0, 300, 300.2, 750, 288232, 200, 250, 50, 285017, 2041, 0, 600000]) {
    expect(at(ms)).toEqual(segments.filter((s) => s.start_ms <= ms && s.end_ms > ms));
  }
  expect(at(250)).toBe(at(250.1));
});

it('serializes overlapping saves and retains the newest draft after a drive failure', async () => {
  let complete!: (v: null) => void;
  const calls = mockCommands({
    save_clip_edit: () => {
      if (calls.length === 1)
        return new Promise((r) => {
          complete = r;
        });
      if (calls.length === 2) throw new Error('Drive missing');
      return null;
    },
  });
  const earlier = { id: 'sample', revision: 'revision', edit: defaultEdit(60000, []) };
  const newer = {
    ...earlier,
    edit: { ...earlier.edit, trim_start_ms: 250 },
    captions: [{ id: 1, start_ms: 250, end_ms: 500, text: 'Keep me' }],
  };
  const a = saveDraft(earlier);
  const b = saveDraft(newer);
  expect(calls).toHaveLength(1);
  expect(readDraft('sample', 'revision')).toEqual(newer);
  expect(readDraft('sample', 'replacement')).toBeUndefined();
  complete(null);
  await a;
  await expect(b).rejects.toThrow('Drive missing');
  await waitForWrites('sample');
  expect(readDraft('sample', 'revision')).toEqual(newer);
  expect(JSON.parse(localStorage.getItem('truongclips.draft.1/sample/revision')!)).toEqual(newer);
  await saveDraft(newer);
  expect(readDraft('sample', 'revision')).toBeUndefined();
  expect(localStorage.getItem('truongclips.draft.1/sample/revision')).toBeNull();
});

it.each([false, true])('starts early with shared opening reads (paused %s)', (paused) => {
  vi.useFakeTimers();
  const { video } = player();
  if (paused) video.pause();
  const scan = vi.fn();
  const stop = afterPlaybackSettles(video, scan, 'shared');
  vi.advanceTimersByTime(99);
  expect(scan).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(scan).toHaveBeenCalledOnce();
  stop();
});

it('preserves the quiet window when the first action is a jump', () => {
  vi.useFakeTimers();
  const { video, event, done } = player();
  video.pause();
  const scan = vi.fn();
  const stop = afterPlaybackSettles(video, scan, 'shared');
  vi.advanceTimersByTime(80);
  video.currentTime = 12;
  event('seeking');
  vi.advanceTimersByTime(2000);
  done();
  vi.advanceTimersByTime(1199);
  expect(scan).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(scan).toHaveBeenCalledOnce();
  stop();
});
