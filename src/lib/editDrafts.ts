import type { CaptionSegment, ClipEditPayload } from '../types/ipc';
import * as api from './tauri';

// This is a recovery copy, never a source of truth for exports. Keys include
// the file identity so replacing a clip at the same path cannot inherit a draft.
const PREFIX = 'truongclips.draft.1/';
export interface EditDraft {
  id: string;
  revision: string;
  edit?: ClipEditPayload;
  captions?: CaptionSegment[];
}
const prefix = (id: string) => PREFIX + encodeURIComponent(id) + '/';
const keyOf = (id: string, revision: string) => prefix(id) + revision;
const pending = new Map<string, EditDraft>();
const writes = new Map<string, Promise<void>>();
const timers = new Map<string, number>();

function store(draft: EditDraft) {
  const key = keyOf(draft.id, draft.revision);
  window.clearTimeout(timers.get(key));
  timers.delete(key);
  try {
    localStorage.setItem(key, JSON.stringify(draft));
  } catch {
    // If the disk or storage quota is full, retain it in memory. Failed
    // saves also block navigation until the user resolves the error.
  }
}
export function stageDraft(draft: EditDraft) {
  const key = keyOf(draft.id, draft.revision);
  pending.set(key, draft);
  if (!timers.has(key)) {
    timers.set(
      key,
      window.setTimeout(() => {
        const latest = pending.get(key);
        if (latest) store(latest);
      }, 120),
    );
  }
}
export function readDraft(id: string, revision: string): EditDraft | undefined {
  const key = keyOf(id, revision);
  const latest = pending.get(key);
  if (latest) return latest;
  let raw;
  try {
    raw = localStorage.getItem(key);
  } catch {
    return;
  }
  if (!raw) return;
  const draft = JSON.parse(raw) as EditDraft;
  if (draft.id !== id || draft.revision !== revision || (!draft.edit && !draft.captions))
    throw new Error('Invalid draft.');
  if (
    draft.captions &&
    (!Array.isArray(draft.captions) ||
      !draft.captions.every(
        (s) =>
          s &&
          typeof s.text === 'string' &&
          Number.isFinite(s.start_ms) &&
          Number.isFinite(s.end_ms) &&
          (s.words == null ||
            (Array.isArray(s.words) &&
              s.words.every(
                (w) =>
                  w &&
                  typeof w.text === 'string' &&
                  Number.isFinite(w.start_ms) &&
                  Number.isFinite(w.end_ms),
              ))),
      ))
  )
    throw new Error('Invalid draft captions.');
  return draft;
}
export function discardDraft(id: string, revision: string) {
  const key = keyOf(id, revision);
  pending.delete(key);
  window.clearTimeout(timers.get(key));
  timers.delete(key);
  try {
    localStorage.removeItem(key);
  } catch {
    /* Storage unavailable. */
  }
}
export function purgeDrafts(id: string) {
  const start = prefix(id);
  const keys = new Set(pending.keys());
  try {
    for (const key of Object.keys(localStorage)) keys.add(key);
  } catch {
    /* Only in memory. */
  }
  for (const key of keys) if (key.startsWith(start)) discardDraft(id, key.slice(start.length));
}
export function waitForWrites(id: string) {
  return writes.get(id)?.catch(() => {});
}
export function saveDraft(draft: EditDraft) {
  const { id, revision, edit, captions } = draft;
  const key = keyOf(id, revision);
  pending.set(key, draft);
  store(draft);
  const write = async () => {
    if (edit) await api.saveClipEdit(id, edit, revision, captions);
    else if (captions) await api.saveTranscript(id, captions, revision);
    if (pending.get(key) === draft) discardDraft(id, revision);
  };
  // Serialize writes per clip, including between editor mounts. A late
  // completion cannot clear or overwrite a more recent recovery copy.
  const prior = writes.get(id);
  const next = prior ? prior.then(write, write) : write();
  writes.set(id, next);
  const done = () => {
    if (writes.get(id) === next) writes.delete(id);
  };
  void next.then(done, done);
  return next;
}
type Guard = (leave: () => void) => void;
let guard: Guard | undefined;
export function guardNavigation(check: Guard) {
  guard = check;
  return () => {
    if (guard === check) guard = undefined;
  };
}
export function navigate(leave: () => void) {
  if (guard) guard(leave);
  else leave();
}
