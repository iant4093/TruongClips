import React, { useEffect, useRef, useState } from 'react';
import type { ClipRecord } from '../types/ipc';

// A page contains complete rows with one, two or three columns. Keep its
// measured space when it scrolls away, without keeping the cards or players.
export const CARD_PAGE = 18;
function WindowedPage({
  clips,
  render,
  first,
  leading,
}: {
  clips: ClipRecord[];
  render: (clip: ClipRecord) => React.ReactNode;
  first: boolean;
  leading?: React.ReactNode;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [visible, setVisible] = useState(first || typeof IntersectionObserver === 'undefined');
  const height = useRef(0);
  useEffect(() => {
    const el = box.current;
    if (!el || typeof IntersectionObserver === 'undefined') return;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (entry.isIntersecting) setVisible(true);
        else if (!el.contains(document.activeElement)) {
          if (el.childElementCount) height.current = entry.boundingClientRect.height;
          setVisible(false);
        }
      },
      { root: el.closest('.content-viewport'), rootMargin: '650px 0px' },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  return (
    <div
      className="grid-3 clip-grid"
      ref={box}
      style={visible ? undefined : { height: height.current || Math.ceil(clips.length / 3) * 292 }}
    >
      {visible && leading}
      {visible && clips.map(render)}
    </div>
  );
}

export function ClipPages({
  clips,
  children,
  leading,
  first,
}: {
  clips: readonly ClipRecord[];
  children: (clip: ClipRecord) => React.ReactNode;
  leading?: React.ReactNode;
  first: boolean;
}) {
  const pages = [];
  for (let i = 0; i < clips.length; i += CARD_PAGE) {
    pages.push(
      <WindowedPage
        key={i}
        clips={clips.slice(i, i + CARD_PAGE)}
        render={children}
        first={first && i === 0}
        leading={i === 0 ? leading : null}
      />,
    );
  }
  return <div className="stack-md">{pages}</div>;
}
