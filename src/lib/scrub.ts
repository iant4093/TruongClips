// Drag feedback follows the pointer, independent of how quickly the drive
// can present another frame. Only the most recent pending target matters.
export function startScrub(
  video: HTMLVideoElement,
  seconds: number,
  resume = !video.paused && !video.ended,
) {
  video.dataset.scrubbing = 'true';
  video.dispatchEvent(new Event('scrubstart'));
  if (!video.paused) video.pause();
  let wanted = seconds;
  let last = Number.NaN;
  let fast = false;
  let frame = 0;
  let closed = false;
  const clamp = (time: number) =>
    Math.max(0, Number.isFinite(video.duration) ? Math.min(video.duration, time) : time);
  const present = () => {
    frame = 0;
    if (closed || video.seeking || wanted === last) return;
    const target = clamp(wanted);
    // Most replay keyframes are one second apart. Fast motion can use a
    // nearby original frame. Slow adjustments and the release stay precise.
    const broad = Number.isFinite(last) && Math.abs(last - target) >= 0.18;
    last = target;
    fast = broad && typeof video.fastSeek === 'function';
    if (fast) video.fastSeek(target);
    else {
      const preview = broad ? clamp(Math.round(target)) : target;
      if (Math.abs(video.currentTime - preview) > 0.0001) video.currentTime = preview;
    }
  };
  const schedule = () => {
    if (!closed && !frame && !video.seeking && last !== wanted)
      frame = requestAnimationFrame(present);
  };
  // A click goes straight to its exact frame. Don't decode the down event
  // as well when it is immediately followed by an up event.
  const hold = window.setTimeout(schedule, 55);
  video.addEventListener('seeked', schedule);
  const close = () => {
    closed = true;
    window.clearTimeout(hold);
    cancelAnimationFrame(frame);
    video.removeEventListener('seeked', schedule);
    delete video.dataset.scrubbing;
    video.dispatchEvent(new Event('scrubend'));
  };
  return {
    video,
    resume,
    move(time: number) {
      wanted = time;
      schedule();
    },
    finish(time = wanted) {
      if (closed) return;
      const exact = clamp(time);
      if (fast || Math.abs(video.currentTime - exact) > 0.0001) video.currentTime = exact;
      close();
      if (resume) void video.play().catch(() => {});
    },
    dispose: close,
  };
}

// Range controls and hover previews don't own the playback clock. Coalesce
// their requests, including the final one if the decoder was still seeking.
export function seekWhenReady(video: HTMLVideoElement, time: number) {
  const seek = () => {
    if (video.seeking) return;
    video.removeEventListener('seeked', seek);
    if (Math.abs(video.currentTime - time) > 0.0001) video.currentTime = time;
  };
  video.addEventListener('seeked', seek);
  seek();
  return () => video.removeEventListener('seeked', seek);
}
