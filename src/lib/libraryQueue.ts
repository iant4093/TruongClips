import * as api from './tauri';
import type { MissingClipsReport } from '../types/ipc';

let running = 0;
const pending = new Set<() => void>();
function pump() {
  while (running < 2 && pending.size) {
    const next = pending.values().next().value!;
    pending.delete(next);
    running++;
    next();
  }
}

// Bound even the IPC queue. Cards dropped during a fast scroll or an editor
// open must not launch a line of abandoned thumbnail jobs in the backend.
export function queueThumbnail(id: string, finish: (path: string | null) => void) {
  let cancelled = false;
  const work = () => {
    void api
      .clipThumbnail(id)
      .catch(() => null)
      .then((path) => {
        if (!cancelled) finish(path);
      })
      .finally(() => {
        running--;
        pump();
      });
  };
  pending.add(work);
  pump();
  return () => {
    cancelled = true;
    pending.delete(work);
  };
}

let check: Promise<MissingClipsReport> | undefined;
let cached: { key: string; at: number; report: MissingClipsReport } | undefined;
export function missingFiles(key: string): Promise<MissingClipsReport> {
  if (cached?.key === key && Date.now() - cached.at < 60000) return Promise.resolve(cached.report);
  if (check) return check.then(() => missingFiles(key));
  check = api
    .checkMissingClips(true)
    .then((report) => {
      cached = { key, at: Date.now(), report };
      return report;
    })
    .finally(() => {
      check = undefined;
    });
  return check;
}
