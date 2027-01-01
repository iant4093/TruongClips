import { navigate } from '../lib/editDrafts';
import { create } from 'zustand';
import {
  buildBaselineWatermark,
  computeUnseenClipIds,
  loadSeenWatermark,
  markClipsSeenInWatermark,
  saveSeenWatermark,
} from '../lib/newClips';
import * as api from '../lib/tauri';
import { useFeedback } from './feedback';
import type {
  AppConfig,
  AppInfo,
  AudioDeviceSummary,
  ClipRecord,
  CollectionRecord,
  CompetingRecorderSummary,
  DaemonStatus,
  ExportJobRecord,
  MacPermissionStatus,
  MonitorSummary,
  StorageBreakdownEntry,
  TagRecord,
  WhisperModelSpec,
} from '../types/ipc';

export type StudioView = 'library' | 'editor' | 'live' | 'exports' | 'trash' | 'settings';

/** Which clips the Clips screen shows: everything, favorites, or one collection (`col:<id>`). */
export type LibraryScope = 'all' | 'favorites' | `col:${string}`;

export interface ToastItem {
  id: number;
  kind: 'info' | 'success' | 'error';
  message: string;
}

interface StudioState {
  activeView: StudioView;
  windowHidden: boolean;
  settingsTarget?: string;
  pendingReplayRequests: number;
  recordingBusy: boolean;
  shareClipId: string | null;
  shareMinimized: boolean;
  libraryScope: LibraryScope;
  selectedClipId: string | null;
  appInfo: AppInfo | null;
  daemonConnected: boolean;
  daemonStatus: DaemonStatus | null;
  cameraUnconfirmed: boolean;
  daemonError: string | null;
  monitors: MonitorSummary[];
  audioDevices: AudioDeviceSummary[];
  competingRecorders: CompetingRecorderSummary[];
  macPermissions: MacPermissionStatus | null;
  config: AppConfig | null;
  clips: ClipRecord[];
  unseenClipIds: string[];
  highlightedNewClipIds: string[];
  trashedClips: ClipRecord[];
  collections: CollectionRecord[];
  tags: TagRecord[];
  storage: StorageBreakdownEntry[];
  exportJobs: ExportJobRecord[];
  whisperModels: WhisperModelSpec[];
  loading: boolean;

  setActiveView: (view: StudioView) => void;
  showLibrary: (scope: LibraryScope) => void;
  openClipInEditor: (clipId: string) => void;
  markClipsSeen: (clipIds: string[]) => void;
  syncHighlightedNewClips: () => void;
  pushToast: (kind: ToastItem['kind'], message: string) => void;
  hydrate: () => Promise<void>;
  refreshLibrary: () => Promise<void>;
  refreshExports: () => Promise<void>;
  removeClipsLocally: (clipIds: string[]) => void;
  renameClip: (clipId: string, title: string | null) => Promise<void>;
  refreshWhisperModels: () => Promise<void>;
  refreshDaemon: () => Promise<void>;
  startDaemon: () => Promise<void>;
  pingDaemon: () => Promise<void>;
  triggerSaveReplay: () => Promise<void>;
  toggleRecording: () => Promise<void>;
  toggleReplayEnabled: () => Promise<void>;
  togglePrivacyMode: () => Promise<void>;
  stopCompetingRecorder: (pid: number) => Promise<void>;
  saveConfig: (
    next: AppConfig,
    options?: { silent?: boolean; preserveFacecam?: boolean },
  ) => Promise<boolean>;
  stopCamera: () => Promise<void>;
  importConfig: (rawJson: string) => Promise<AppConfig>;
  importConfigFromFile: (inputPath: string) => Promise<AppConfig>;
  refreshMacPermissions: () => Promise<MacPermissionStatus | null>;
  requestMacPermission: (kind: api.MacPermissionKind) => Promise<MacPermissionStatus | null>;
  resetMacPermissions: () => Promise<MacPermissionStatus | null>;
  restartApp: () => Promise<void>;
  dismissMacPostUpdateModal: () => Promise<void>;
}

let daemonReqSeq = 0;
let libraryReqSeq = 0;
let exportsSeq = 0;
// A paged refresh can cross a user action. Keep newer confirmed row
// changes when merging a response that started before the action.
function reconcileClips(rows: ClipRecord[], before: ClipRecord[], current: ClipRecord[]) {
  if (before === current) return rows;
  const original = new Map(before.map((c) => [c.id, c]));
  const now = new Map(current.map((c) => [c.id, c]));
  // Trashing and restoring clips can complete after the snapshot was read.
  const fetched = new Set(rows.map((c) => c.id));
  const added = current.filter((c) => !original.has(c.id) && !fetched.has(c.id));
  return added.concat(
    rows
      .filter((c) => !original.has(c.id) || now.has(c.id))
      .map((c) => {
        const old = original.get(c.id),
          latest = now.get(c.id);
        if (!old || !latest || old === latest) return c;
        return {
          ...c,
          is_favorite: old.is_favorite === latest.is_favorite ? c.is_favorite : latest.is_favorite,
          title: old.title === latest.title ? c.title : latest.title,
        };
      }),
  );
}
let configReqSeq = 0;
let deferredLibraryRefresh = false;
let uiTriggerSavesInFlight = 0;
let macModalDismissed = false;

export const useStudioStore = create<StudioState>((set, get) => ({
  activeView: 'library',
  windowHidden: false,
  shareClipId: null,
  shareMinimized: false,
  pendingReplayRequests: 0,
  recordingBusy: false,
  libraryScope: 'all',
  selectedClipId: null,
  appInfo: null,
  daemonConnected: false,
  daemonStatus: null,
  cameraUnconfirmed: false,
  daemonError: null,
  monitors: [],
  audioDevices: [],
  competingRecorders: [],
  macPermissions: null,
  config: null,
  clips: [],
  unseenClipIds: [],
  highlightedNewClipIds: [],
  trashedClips: [],
  collections: [],
  tags: [],
  storage: [],
  exportJobs: [],
  whisperModels: [],
  loading: false,

  setActiveView: (view) =>
    navigate(() =>
      set((s) => ({
        activeView: view,
        // When leaving the Clips grid, drop visit-only New highlights for clips already seen.
        highlightedNewClipIds:
          s.activeView === 'library' && view !== 'library'
            ? s.highlightedNewClipIds.filter((id) => s.unseenClipIds.includes(id))
            : s.highlightedNewClipIds,
      })),
    ),

  showLibrary: (scope) =>
    navigate(() =>
      set((s) => ({
        activeView: 'library',
        libraryScope: scope,
        highlightedNewClipIds:
          s.activeView === 'library' && s.libraryScope !== scope
            ? s.highlightedNewClipIds.filter((id) => s.unseenClipIds.includes(id))
            : s.highlightedNewClipIds,
      })),
    ),

  openClipInEditor: (clipId) =>
    navigate(() => {
      if (get().daemonConnected && get().config?.ai.wake_word_enabled) {
        void api.captureControl('protect', clipId).catch(() => {});
      }
      get().markClipsSeen([clipId]);
      set((s) => ({
        selectedClipId: clipId,
        activeView: 'editor',
        highlightedNewClipIds: s.highlightedNewClipIds.filter(
          (id) => id !== clipId && s.unseenClipIds.includes(id),
        ),
      }));
      if (api.isTauriRuntime()) {
        void api.markClipWatched(clipId).catch(() => {});
      }
    }),

  markClipsSeen: (clipIds) => {
    if (clipIds.length === 0) return;
    const { clips, unseenClipIds } = get();
    const unseenSet = new Set(unseenClipIds);
    const relevant = clipIds.filter((id) => unseenSet.has(id));
    if (relevant.length === 0) return;
    const existing = loadSeenWatermark() ?? buildBaselineWatermark(clips);
    const nextWatermark = markClipsSeenInWatermark(clips, existing, relevant);
    saveSeenWatermark(nextWatermark);
    const nextUnseen = computeUnseenClipIds(clips, nextWatermark);
    set({ unseenClipIds: nextUnseen });
  },

  syncHighlightedNewClips: () =>
    set((s) => ({
      highlightedNewClipIds: s.highlightedNewClipIds.filter((id) => s.unseenClipIds.includes(id)),
    })),

  // Toasts are the shared ones (store/feedback.ts, shown by <FeedbackHost /> in App).
  pushToast: (kind, message) => {
    useFeedback.getState().push({ tone: kind, message });
  },

  hydrate: async () => {
    const dSeq = ++daemonReqSeq;
    const lSeq = ++libraryReqSeq;
    const { clips: before, trashedClips: beforeTrash } = get();
    const cSeq = ++configReqSeq;
    set({ loading: true });
    try {
      const results = await Promise.allSettled([
        api.getAppInfo(),
        api.getDaemonStatus(),
        api.getConfig(),
        api.listClips(false, () => lSeq === libraryReqSeq),
        api.listTrashedClips(),
        api.listCollections(),
        api.listTags(),
        api.listMonitors(),
        api.listAudioDevices(),
        api.detectCompetingRecorders(),
        api.getMacPermissions(),
        api.listWhisperModels(),
      ]);

      const patch: Partial<StudioState> = {};
      const failures: string[] = [];

      if (results[0].status === 'fulfilled') patch.appInfo = results[0].value;
      else failures.push('app info');

      if (dSeq === daemonReqSeq) {
        if (results[1].status === 'fulfilled') {
          patch.daemonConnected = results[1].value.connected;
          patch.daemonStatus = results[1].value.status;
          patch.daemonError = results[1].value.error;
        } else {
          patch.daemonConnected = false;
          patch.daemonError = String(results[1].reason);
        }
        if (results[9].status === 'fulfilled') patch.competingRecorders = results[9].value;
      }

      if (cSeq === configReqSeq) {
        if (results[2].status === 'fulfilled') patch.config = results[2].value;
        else failures.push('config');
      }

      if (lSeq === libraryReqSeq) {
        if (results[3].status === 'fulfilled') {
          const loadedClips = reconcileClips(results[3].value, before, get().clips);
          patch.clips = loadedClips;
          let watermark = loadSeenWatermark();
          if (!watermark) {
            watermark = buildBaselineWatermark(loadedClips);
            saveSeenWatermark(watermark);
          }
          const unseen = computeUnseenClipIds(loadedClips, watermark);
          patch.unseenClipIds = unseen;
          patch.highlightedNewClipIds = unseen;
        } else {
          failures.push('clips');
        }

        if (results[4].status === 'fulfilled')
          patch.trashedClips = reconcileClips(results[4].value, beforeTrash, get().trashedClips);
        if (results[5].status === 'fulfilled') patch.collections = results[5].value;
        if (results[6].status === 'fulfilled') patch.tags = results[6].value;
      }

      if (results[7].status === 'fulfilled') patch.monitors = results[7].value;
      if (results[8].status === 'fulfilled') patch.audioDevices = results[8].value;
      if (results[10].status === 'fulfilled') patch.macPermissions = results[10].value;
      if (results[11].status === 'fulfilled') patch.whisperModels = results[11].value;

      set(patch);

      if (failures.length > 0) {
        get().pushToast('error', `Couldn't load ${failures.join(', ')}.`);
      }
    } finally {
      set({ loading: false });
    }
  },

  refreshExports: async () => {
    if (get().activeView !== 'exports') return;
    const seq = ++exportsSeq;
    const [jobs, totals] = await Promise.allSettled([api.listExportJobs(), api.storageBreakdown()]);
    if (seq !== exportsSeq) return;
    set({
      ...(jobs.status === 'fulfilled' ? { exportJobs: jobs.value } : {}),
      ...(totals.status === 'fulfilled' ? { storage: totals.value } : {}),
    });
  },

  refreshLibrary: async () => {
    const seq = ++libraryReqSeq;
    const { clips: before, trashedClips: beforeTrash } = get();
    const results = await Promise.allSettled([
      api.listClips(false, () => seq === libraryReqSeq),
      api.listTrashedClips(),
      api.listCollections(),
      api.listTags(),
    ]);
    if (seq !== libraryReqSeq) return;
    const patch: Partial<StudioState> = {};
    if (results[0].status === 'fulfilled') {
      const loadedClips = reconcileClips(results[0].value, before, get().clips);
      patch.clips = loadedClips;
      let watermark = loadSeenWatermark();
      if (!watermark) {
        watermark = buildBaselineWatermark(loadedClips);
        saveSeenWatermark(watermark);
      }
      const unseen = computeUnseenClipIds(loadedClips, watermark);
      const validIds = new Set(loadedClips.map((c) => c.id));
      const mergedHighlights = Array.from(
        new Set([...get().highlightedNewClipIds.filter((id) => validIds.has(id)), ...unseen]),
      );
      patch.unseenClipIds = unseen;
      patch.highlightedNewClipIds = mergedHighlights;
    }
    if (results[1].status === 'fulfilled')
      patch.trashedClips = reconcileClips(results[1].value, beforeTrash, get().trashedClips);
    if (results[2].status === 'fulfilled') {
      patch.collections = results[2].value;
      const scope = get().libraryScope;
      if (scope.startsWith('col:') && !results[2].value.some((c) => `col:${c.id}` === scope)) {
        patch.libraryScope = 'all';
      }
    }
    if (results[3].status === 'fulfilled') patch.tags = results[3].value;
    set(patch);
    if (get().activeView === 'exports') void get().refreshExports();
  },

  removeClipsLocally: (clipIds) => {
    if (clipIds.length === 0) return;
    const idSet = new Set(clipIds);
    const nowSecs = Math.floor(Date.now() / 1000);
    set((s) => {
      const removed = s.clips
        .filter((c) => idSet.has(c.id))
        .map((c) => ({ ...c, deleted_at: nowSecs }));
      return {
        clips: s.clips.filter((c) => !idSet.has(c.id)),
        unseenClipIds: s.unseenClipIds.filter((id) => !idSet.has(id)),
        highlightedNewClipIds: s.highlightedNewClipIds.filter((id) => !idSet.has(id)),
        trashedClips: removed.length > 0 ? [...removed, ...s.trashedClips] : s.trashedClips,
      };
    });
  },

  renameClip: async (clipId, rawTitle) => {
    const cleaned = rawTitle?.trim() ? rawTitle.trim().slice(0, 120) : null;
    set((s) => ({
      clips: s.clips.map((c) => (c.id === clipId ? { ...c, title: cleaned } : c)),
    }));
    if (!api.isTauriRuntime()) return;
    try {
      if (!(await api.renameClip(clipId, cleaned))) throw new Error('Clip no longer available.');
    } catch (err) {
      get().pushToast('error', `Could not rename clip: ${String(err)}`);
      await get().refreshLibrary();
    }
  },

  refreshWhisperModels: async () => {
    try {
      const whisperModels = await api.listWhisperModels();
      set({ whisperModels });
    } catch {
      // ignore
    }
  },

  refreshDaemon: async () => {
    const seq = ++daemonReqSeq;
    try {
      const daemon = await api.getDaemonStatus();
      if (seq !== daemonReqSeq) return;
      const prevStatus = get().daemonStatus;
      const changes = prevStatus
        ? (daemon.status?.saves?.filter(
            (job) => !prevStatus.saves?.some((old) => old.id === job.id && old.phase === job.phase),
          ) ?? [])
        : [];
      const newlyUndone = changes.filter((job) => job.phase === 'canceled' && job.clip_id);
      const completed = changes.filter((job) => job.phase === 'ready');
      for (const job of changes) {
        if (job.phase === 'ready' && job.detail) get().pushToast('info', job.detail);
        if (job.phase === 'failed' && job.detail) get().pushToast('error', job.detail);
        if (job.phase === 'canceled')
          get().pushToast(
            'info',
            job.clip_id ? 'Replay moved to Recently Deleted.' : 'Replay canceled.',
          );
      }
      const prevSaved = prevStatus?.clips_saved;
      const nextSaved = daemon.status?.clips_saved;
      const recovered = (daemon.status?.recovered_clips ?? 0) > (prevStatus?.recovered_clips ?? 0);
      const added = (nextSaved ?? 0) - (prevSaved ?? nextSaved ?? 0);
      // Reconcile after a restart too, even when the new daemon's counter
      // has already reset to zero or a status poll briefly disconnected.
      const restarted = prevStatus && prevStatus.pid !== daemon.status?.pid;
      const changed = restarted || recovered || added > 0 || newlyUndone.length > 0;
      const recorders = daemon.status?.competing_recorders;
      const current = get().competingRecorders;
      // Keep the memoized library out of the recorder's heartbeat.
      const competingRecorders =
        recorders &&
        (recorders.length !== current.length ||
          recorders.some((r, i) => JSON.stringify(r) !== JSON.stringify(current[i])))
          ? recorders
          : current;
      set({
        daemonConnected: daemon.connected,
        daemonStatus: daemon.status,
        cameraUnconfirmed: daemon.status?.facecam
          ? false
          : get().cameraUnconfirmed ||
            !!(prevStatus?.facecam && prevStatus.facecam.state !== 'off'),
        daemonError: daemon.error,
        competingRecorders,
      });
      // Treat one status update as one library change, even if several saves
      // and an undo complete together. Starting a save only needs a status refresh.
      if (changed) deferredLibraryRefresh = true;
      if (
        daemon.status?.health?.recording_interrupted &&
        !prevStatus?.health?.recording_interrupted &&
        !changes.some((j) => j.session && j.detail && (j.phase === 'ready' || j.phase === 'failed'))
      ) {
        get().pushToast(
          'error',
          'Recording stopped early. Check the library for recovered footage.',
        );
      }
      if (
        deferredLibraryRefresh &&
        daemon.status &&
        !daemon.status.game_in_foreground &&
        !get().recordingBusy &&
        !get().windowHidden &&
        !document.hidden
      ) {
        deferredLibraryRefresh = false;
        // The tray already acknowledged the save, even if this window
        // was minimized. Don't replay the success toast when it wakes.
        // A specific warning replaces the generic "saved" message for that file.
        const confirmations = added - completed.filter((j) => j.detail).length;
        if (confirmations > 0 && !get().config?.daemon?.borderless_toast_enabled) {
          const recording = completed.some((j) => j.session && !j.detail);
          get().pushToast(
            'success',
            confirmations === 1
              ? recording
                ? daemon.status.health?.recording_interrupted
                  ? 'Partial recording recovered.'
                  : 'Recording saved!'
                : 'Replay saved!'
              : confirmations + ' clips saved!',
          );
        }
        void get().refreshLibrary();
      }
    } catch (err) {
      if (seq !== daemonReqSeq) return;
      if (get().daemonStatus) deferredLibraryRefresh = true;
      set({
        daemonConnected: false,
        daemonStatus: null,
        cameraUnconfirmed:
          get().cameraUnconfirmed ||
          !!(get().daemonStatus?.facecam && get().daemonStatus?.facecam?.state !== 'off'),
        daemonError: String(err),
      });
    }
  },

  startDaemon: async () => {
    try {
      const msg = await api.startDaemon();
      get().pushToast('success', msg);
      await get().refreshDaemon();
    } catch (err) {
      get().pushToast('error', String(err));
    }
  },

  pingDaemon: async () => {
    try {
      const res = await api.pingDaemon();
      if (res.ok) {
        get().pushToast('success', 'The recorder is running.');
        await get().refreshDaemon();
      } else {
        get().pushToast('error', res.error ?? "The recorder isn't responding.");
      }
    } catch (err) {
      get().pushToast('error', String(err));
    }
  },

  triggerSaveReplay: async () => {
    uiTriggerSavesInFlight += 1;
    set({ pendingReplayRequests: uiTriggerSavesInFlight });
    try {
      await api.triggerSaveReplay();
      await get().refreshDaemon();
    } catch (err) {
      get().pushToast('error', String(err));
    } finally {
      uiTriggerSavesInFlight = Math.max(0, uiTriggerSavesInFlight - 1);
      set({ pendingReplayRequests: uiTriggerSavesInFlight });
    }
  },

  toggleRecording: async () => {
    if (get().recordingBusy || get().daemonStatus?.recording_transition) return;
    const stopping = get().daemonStatus?.state === 'recording_session';
    set({ recordingBusy: true });
    try {
      const msg = await api.captureControl(stopping ? 'stop' : 'start');
      get().pushToast('info', msg);
      await get().refreshDaemon();
      if (stopping) {
        if (get().daemonStatus?.game_in_foreground || get().windowHidden || document.hidden)
          deferredLibraryRefresh = true;
        else {
          deferredLibraryRefresh = false;
          void get().refreshLibrary();
        }
      }
    } catch (err) {
      get().pushToast('error', String(err));
    } finally {
      set({ recordingBusy: false });
    }
  },

  toggleReplayEnabled: async () => {
    const prevStatus = get().daemonStatus;
    const prevConfig = get().config;
    const current = prevStatus?.replay_enabled ?? prevConfig?.buffer.enabled ?? true;
    const next = !current;
    // Optimistically flip state so the button/switch transitions cleanly in one frame.
    set({
      daemonStatus: prevStatus
        ? {
            ...prevStatus,
            replay_enabled: next,
            state:
              prevStatus.state === 'recording_session'
                ? prevStatus.state
                : next
                  ? 'buffering'
                  : 'idle',
          }
        : prevStatus,
      config: prevConfig
        ? { ...prevConfig, buffer: { ...prevConfig.buffer, enabled: next } }
        : prevConfig,
    });
    try {
      const msg = await api.setReplayEnabled(next);
      get().pushToast('info', msg);
      await get().refreshDaemon();
    } catch (err) {
      set({ daemonStatus: prevStatus, config: prevConfig });
      get().pushToast('error', String(err));
    }
  },

  togglePrivacyMode: async () => {
    const prevStatus = get().daemonStatus;
    const current = prevStatus?.privacy_mode_active ?? false;
    const next = !current;
    set({
      daemonStatus: prevStatus ? { ...prevStatus, privacy_mode_active: next } : prevStatus,
    });
    try {
      const msg = await api.setPrivacyMode(next);
      get().pushToast('info', msg);
      await get().refreshDaemon();
    } catch (err) {
      set({ daemonStatus: prevStatus });
      get().pushToast('error', String(err));
    }
  },

  stopCompetingRecorder: async (pid) => {
    try {
      const msg = await api.stopCompetingRecorder(pid);
      get().pushToast('success', msg);
      await get().refreshDaemon();
    } catch (err) {
      get().pushToast('error', String(err));
    }
  },

  stopCamera: async () => {
    const seq = ++configReqSeq;
    set({ cameraUnconfirmed: true });
    try {
      const saved = await api.stopCamera();
      if (seq === configReqSeq) set({ config: saved, cameraUnconfirmed: false });
    } catch (err) {
      get().pushToast('error', String(err));
      const saved = await api.getConfig().catch(() => null);
      if (saved && seq === configReqSeq) set({ config: saved });
    } finally {
      await get().refreshDaemon();
    }
  },

  saveConfig: async (next, options) => {
    const cSeq = ++configReqSeq;
    try {
      const saved = await api.updateConfig(next, options?.preserveFacecam);
      if (cSeq === configReqSeq) {
        set({ config: saved });
      }
      if (!options?.silent) {
        get().pushToast('success', 'Settings saved.');
      }
      await get().refreshDaemon();
      return true;
    } catch (err) {
      get().pushToast('error', String(err));
      // A write can succeed before the recorder times out. Never re-enable
      // the camera from a stale copy on a later microphone change.
      const saved = await api.getConfig().catch(() => null);
      if (
        saved &&
        cSeq === configReqSeq &&
        JSON.stringify(saved.facecam) !== JSON.stringify(get().config?.facecam)
      ) {
        set({ config: saved, cameraUnconfirmed: true });
      }
      await get().refreshDaemon();
      return false;
    }
  },

  importConfig: async (rawJson) => {
    const cSeq = ++configReqSeq;
    const imported = await api.importPortableConfig(rawJson);
    if (cSeq === configReqSeq) {
      set({ config: imported });
    }
    await get().refreshDaemon();
    return imported;
  },

  importConfigFromFile: async (inputPath) => {
    const cSeq = ++configReqSeq;
    const imported = await api.loadPortableConfigFile(inputPath);
    if (cSeq === configReqSeq) {
      set({ config: imported });
    }
    await get().refreshDaemon();
    return imported;
  },

  refreshMacPermissions: async () => {
    try {
      const next = await api.getMacPermissions();
      if (!next) return null;
      const merged = macModalDismissed ? { ...next, post_update_regrant_recommended: false } : next;
      set({ macPermissions: merged });
      return merged;
    } catch {
      return null;
    }
  },

  requestMacPermission: async (kind) => {
    try {
      const next = await api.requestMacPermission(kind);
      if (!next) return null;
      const merged = macModalDismissed ? { ...next, post_update_regrant_recommended: false } : next;
      set({ macPermissions: merged });
      void get().refreshDaemon();
      return merged;
    } catch (err) {
      get().pushToast('error', String(err));
      return null;
    }
  },

  resetMacPermissions: async () => {
    try {
      const next = await api.resetMacPermissions();
      if (!next) return null;
      macModalDismissed = false;
      set({ macPermissions: next });
      get().pushToast(
        'info',
        'Permissions reset. Click Allow on each item, then restart TruongClips.',
      );
      void get().refreshDaemon();
      return next;
    } catch (err) {
      get().pushToast('error', String(err));
      return null;
    }
  },

  restartApp: async () => {
    try {
      await api.restartApp();
    } catch (err) {
      get().pushToast('error', `Couldn't restart TruongClips: ${String(err)}`);
    }
  },

  dismissMacPostUpdateModal: async () => {
    macModalDismissed = true;
    try {
      if (api.isTauriRuntime()) {
        await api.dismissPostUpdateMarker();
      }
    } catch (err) {
      get().pushToast('error', `Couldn't save that: ${String(err)}`);
    } finally {
      set((s) => ({
        macPermissions: s.macPermissions
          ? { ...s.macPermissions, post_update_regrant_recommended: false }
          : null,
      }));
    }
  },
}));
