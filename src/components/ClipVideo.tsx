import { useCallback, type ComponentPropsWithRef } from 'react';

// Revoking native reads doesn't flush frames already buffered by the browser.
// Stop the decoder explicitly, including when a hover or fast switch abandons
// a pending load. A Strict Mode ref replay keeps its element connected.
export function ClipVideo({ ref, ...props }: ComponentPropsWithRef<'video'>) {
  const attach = useCallback(
    (video: HTMLVideoElement | null) => {
      if (!video) return;
      const detach = typeof ref === 'function' ? ref(video) : undefined;
      if (ref && typeof ref !== 'function') ref.current = video;
      return () => {
        if (detach) detach();
        else if (typeof ref === 'function') ref(null);
        else if (ref?.current === video) ref.current = null;
        queueMicrotask(() => {
          if (video.isConnected || !video.hasAttribute('src')) return;
          const loading =
            video.networkState !== HTMLMediaElement.NETWORK_EMPTY || !!video.currentSrc;
          if (!video.paused) video.pause();
          video.removeAttribute('src');
          if (loading) video.load();
        });
      };
    },
    [ref],
  );
  return <video {...props} ref={attach} />;
}
