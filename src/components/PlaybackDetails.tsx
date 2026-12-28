import { useEffect, useRef, useState } from 'react';
import { pushEscapeLayer, popEscapeLayer } from '../lib/escapeStack';
import type { PlaybackStats } from '../lib/playbackStats';

export function PlaybackDetails({
  stats,
  label,
  video,
}: {
  stats: PlaybackStats;
  label: string;
  video: React.RefObject<HTMLVideoElement | null>;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [snapshot, setSnapshot] = useState('');
  const layer = useRef<ReturnType<typeof pushEscapeLayer> | undefined>(undefined);
  useEffect(
    () => () => {
      if (layer.current) popEscapeLayer(layer.current);
    },
    [],
  );
  function open() {
    const quality = video.current?.getVideoPlaybackQuality?.();
    const gap = stats.observed
      ? stats.largestGapMs
        ? stats.largestGapMs + ' ms at ' + stats.gapAt.toFixed(3) + 's'
        : 'None observed'
      : 'No data';
    setSnapshot(
      [
        'Video timestamp gaps · ' + gap,
        'Buffering · ' +
          (stats.waits
            ? stats.waits + ' times, longest ' + stats.longestWaitMs + ' ms'
            : 'None observed'),
        'Player drops · ' +
          (quality
            ? quality.droppedVideoFrames + ' of ' + quality.totalVideoFrames + ' frames'
            : 'No data'),
      ].join('\n'),
    );
    layer.current = pushEscapeLayer();
    dialog.current?.showModal();
  }
  return (
    <>
      <button
        type="button"
        className="badge tabular playback-details"
        title="Playback details"
        onClick={open}
      >
        {label}
      </button>
      <dialog
        ref={dialog}
        className="panel confirm-dialog playback-dialog"
        aria-label="Playback details"
        onClose={() => {
          if (layer.current != null) popEscapeLayer(layer.current);
          layer.current = undefined;
        }}
      >
        <h3>Playback details</h3>
        <p className="tabular selectable" style={{ whiteSpace: 'pre-line', lineHeight: 1.8 }}>
          {snapshot}
        </p>
        <p>
          Gaps between video timestamps can come from the recording. Buffering is time the player
          spent waiting for data. These timings exclude seeks and events under 100 ms.
        </p>
        <div className="confirm-actions">
          <button type="button" className="button" onClick={() => dialog.current?.close()}>
            Close
          </button>
        </div>
      </dialog>
    </>
  );
}
