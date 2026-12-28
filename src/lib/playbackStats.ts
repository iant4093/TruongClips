// Per-open counters only. Observe frames already supplied by the player,
// without probing or rereading the media or recording any clip identifiers.
export class PlaybackStats {
  waits = 0;
  longestWaitMs = 0;
  largestGapMs = 0;
  gapAt = 0;
  observed = false;
  private previous?: Pick<VideoFrameCallbackMetadata, 'mediaTime' | 'presentedFrames'>;
  private waitStarted?: number;
  private dropped = 0;
  private sampledAt = 0;
  private playing = false;
  constructor(private readonly fps: number) {}

  frame(
    next: Pick<VideoFrameCallbackMetadata, 'mediaTime' | 'presentedFrames'>,
    video: HTMLVideoElement,
  ) {
    if (video.paused || video.seeking || document.hidden || !this.playing) return;
    if (typeof video.getVideoPlaybackQuality !== 'function') return;
    this.observed = true;
    const previous = this.previous;
    this.previous = next;
    if (!previous) return;
    const interval = (next.mediaTime - previous.mediaTime) * 1000;
    const gap =
      interval >= Math.max(100, 4000 / (this.fps || 30)) &&
      next.presentedFrames === previous.presentedFrames + 1;
    // Sample at most once per second during continuous video. Otherwise a
    // single early decoder drop would hide an unrelated gap minutes later.
    if (!gap && next.mediaTime - this.sampledAt < 1) return;
    this.sampledAt = next.mediaTime;
    const dropped = video.getVideoPlaybackQuality().droppedVideoFrames;
    if (gap && this.dropped === dropped && interval > this.largestGapMs) {
      this.largestGapMs = Math.round(interval);
      this.gapAt = previous.mediaTime;
    }
    this.dropped = dropped;
  }

  attach(video: HTMLVideoElement) {
    const reset = () => {
      this.previous = undefined;
      this.playing = false;
      this.waitStarted = undefined;
    };
    const playing = () => {
      if (video.seeking || video.paused || document.hidden) return;
      if (this.waitStarted != null) {
        const ms = Math.round(performance.now() - this.waitStarted);
        if (ms >= 100) {
          this.waits++;
          this.longestWaitMs = Math.max(ms, this.longestWaitMs);
        }
      }
      reset();
      this.playing = true;
      this.sampledAt = video.currentTime;
      this.dropped = video.getVideoPlaybackQuality?.().droppedVideoFrames ?? 0;
    };
    const waiting = () => {
      if (!this.playing || video.seeking || video.paused || document.hidden) return;
      reset();
      this.waitStarted = performance.now();
    };
    const visibility = () => (document.hidden ? reset() : playing());
    const events = { waiting, playing, seeking: reset, pause: reset, emptied: reset, error: reset };
    for (const [name, fn] of Object.entries(events)) video.addEventListener(name, fn);
    document.addEventListener('visibilitychange', visibility);
    if (video.readyState >= 3) playing();
    return () => {
      reset();
      for (const [name, fn] of Object.entries(events)) video.removeEventListener(name, fn);
      document.removeEventListener('visibilitychange', visibility);
    };
  }
}
