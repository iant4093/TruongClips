import {
  useCallback,
  useEffect,
  useMemo,
  useLayoutEffect,
  useRef,
  useState,
  type MutableRefObject,
} from 'react';
import type { CaptionSegment, ClipEditPayload } from '../types/ipc';
import { notifyError, notifyInfo } from '../store/feedback';
import { discardDraft, guardNavigation, saveDraft, stageDraft, type EditDraft } from './editDrafts';
import { useAutoUpdateBusy } from './autoUpdate';

type Status = 'saved' | 'saving' | 'error';
interface Snapshot {
  draft: EditDraft;
  editJson: string;
  captionsJson: string;
}
interface Inputs {
  clipId: string | null;
  revision: string | undefined;
  edit: ClipEditPayload;
  trimStart: number;
  trimEnd: number | null;
  captions: CaptionSegment[];
  captionReadError: boolean;
  savedEdit: MutableRefObject<string>;
  savedCaptions: MutableRefObject<string>;
}

export function useEditAutosave({
  clipId,
  revision,
  edit,
  trimStart,
  trimEnd,
  captions,
  captionReadError,
  savedEdit,
  savedCaptions,
}: Inputs) {
  const [status, setStatus] = useState<Status>('saved');
  const [blocked, setBlocked] = useState<(() => void) | null>(null);
  const latest = useRef<Snapshot | null>(null);
  const writing = useRef<{ snapshot: Snapshot; result: Promise<boolean> } | null>(null);
  const attempt = useRef({ id: 0 });
  const failed = useRef(false);
  useAutoUpdateBusy(
    status === 'error'
      ? 'The editor has unsaved changes'
      : status === 'saving'
        ? 'Edits are being saved'
        : null,
  );

  const flush = useCallback(
    (announce = false): Promise<boolean> => {
      const snapshot = latest.current;
      if (!snapshot) return Promise.resolve(true);
      if (writing.current?.snapshot === snapshot) return writing.current.result;
      setStatus('saving');
      const result = saveDraft(snapshot.draft).then(
        () => {
          if (writing.current?.snapshot !== snapshot) return false;
          writing.current = null;
          failed.current = false;
          if (snapshot.draft.edit) savedEdit.current = snapshot.editJson;
          if (snapshot.draft.captions) savedCaptions.current = snapshot.captionsJson;
          if (latest.current !== snapshot) return false;
          latest.current = null;
          setStatus('saved');
          if (announce) notifyInfo('Changes saved.');
          return true;
        },
        (err) => {
          if (writing.current?.snapshot === snapshot) {
            writing.current = null;
            failed.current = true;
            setStatus('error');
            notifyError(err, 'Couldn’t save your edits');
          }
          return false;
        },
      );
      writing.current = { snapshot, result };
      return result;
    },
    [savedEdit, savedCaptions],
  );

  const editJson = useMemo(() => JSON.stringify(edit), [edit]);
  const captionsJson = useMemo(() => JSON.stringify(captions), [captions]);
  useLayoutEffect(() => {
    if (!clipId || !revision) return;
    const inFlight = writing.current?.snapshot.draft;
    const editDirty = editJson !== savedEdit.current || !!inFlight?.edit;
    const captionsDirty =
      !captionReadError && (captionsJson !== savedCaptions.current || !!inFlight?.captions);
    if (!editDirty && !captionsDirty) {
      latest.current = null;
      failed.current = false;
      discardDraft(clipId, revision);
      setStatus('saved');
      return;
    }
    const draft: EditDraft = { id: clipId, revision };
    if (editDirty) draft.edit = { ...edit, trim_start_ms: trimStart, trim_end_ms: trimEnd };
    if (captionsDirty) draft.captions = captions;
    latest.current = { draft, editJson, captionsJson };
    stageDraft(draft);
    setStatus('saving');
    const timer = window.setTimeout(() => {
      void flush();
    }, 600);
    return () => window.clearTimeout(timer);
  }, [
    clipId,
    revision,
    edit,
    trimStart,
    trimEnd,
    captions,
    captionReadError,
    savedEdit,
    savedCaptions,
    flush,
    editJson,
    captionsJson,
  ]);

  const leaveAfterSaving = useCallback(
    (leave: () => void) => {
      const id = ++attempt.current.id;
      void flush().then((ok) => {
        if (id !== attempt.current.id) return;
        if (ok) {
          setBlocked(null);
          leave();
        } else if (failed.current) setBlocked(() => leave);
        else if (latest.current)
          notifyInfo('You made another edit. Finish editing before leaving.');
      });
    },
    [flush],
  );

  useEffect(() => {
    const navigation = attempt.current;
    const unguard = guardNavigation((leave) => {
      if (!latest.current) leave();
      else if (failed.current) setBlocked(() => leave);
      else leaveAfterSaving(leave);
    });
    const beforeUnload = (e: BeforeUnloadEvent) => {
      if (!latest.current) return;
      void flush();
      e.preventDefault();
    };
    window.addEventListener('beforeunload', beforeUnload);
    return () => {
      navigation.id++;
      unguard();
      window.removeEventListener('beforeunload', beforeUnload);
      // A library notification can remove a clip without going through navigation.
      if (latest.current) void flush();
    };
  }, [flush, leaveAfterSaving]);

  const discard = () => {
    if (!blocked || writing.current) return;
    const draft = latest.current?.draft;
    if (draft) discardDraft(draft.id, draft.revision);
    latest.current = null;
    failed.current = false;
    setBlocked(null);
    setStatus('saved');
    blocked();
  };
  const stay = useCallback(() => {
    attempt.current.id++;
    setBlocked(null);
  }, []);
  const retry = () => {
    if (blocked) leaveAfterSaving(blocked);
    else void flush(true);
  };
  return { status, flush, blocked: !!blocked, discard, stay, retry };
}
