import { create } from 'zustand';
import * as api from '../lib/tauri';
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

export interface ToastItem {
  id: number;
  kind: 'info' | 'success' | 'error';
  message: string;
}

interface StudioState {
  activeView: StudioView;
  selectedClipId: string | null;
  appInfo: AppInfo | null;
  daemonConnected: boolean;
  daemonStatus: DaemonStatus | null;
  daemonError: string | null;
  monitors: MonitorSummary[];
  audioDevices: AudioDeviceSummary[];
  competingRecorders: CompetingRecorderSummary[];
  macPermissions: MacPermissionStatus | null;
  config: AppConfig | null;
  clips: ClipRecord[];
  trashedClips: ClipRecord[];
  collections: CollectionRecord[];
  tags: TagRecord[];
  storage: StorageBreakdownEntry[];
  exportJobs: ExportJobRecord[];
  whisperModels: WhisperModelSpec[];
  loading: boolean;
  toasts: ToastItem[];

  setActiveView: (view: StudioView) => void;
  openClipInEditor: (clipId: string) => void;
  pushToast: (kind: ToastItem['kind'], message: string) => void;
  dismissToast: (id: number) => void;
  hydrate: () => Promise<void>;
  refreshLibrary: () => Promise<void>;
  refreshDaemon: () => Promise<void>;
  startDaemon: () => Promise<void>;
  pingDaemon: () => Promise<void>;
  triggerSaveReplay: () => Promise<void>;
  toggleRecording: () => Promise<void>;
  togglePrivacyMode: () => Promise<void>;
  stopCompetingRecorder: (pid: number) => Promise<void>;
  saveConfig: (next: AppConfig) => Promise<void>;
  dismissMacPostUpdateModal: () => Promise<void>;
}

let nextToastId = 1;

export const useStudioStore = create<StudioState>((set, get) => ({
  activeView: 'library',
  selectedClipId: null,
  appInfo: null,
  daemonConnected: false,
  daemonStatus: null,
  daemonError: null,
  monitors: [],
  audioDevices: [],
  competingRecorders: [],
  macPermissions: null,
  config: null,
  clips: [],
  trashedClips: [],
  collections: [],
  tags: [],
  storage: [],
  exportJobs: [],
  whisperModels: [],
  loading: false,
  toasts: [],

  setActiveView: (view) => set({ activeView: view }),

  openClipInEditor: (clipId) => {
    set({ selectedClipId: clipId, activeView: 'editor' });
    if (api.isTauriRuntime()) {
      void api.markClipWatched(clipId).catch(() => {});
    }
  },

  pushToast: (kind, message) => {
    const id = nextToastId++;
    set((s) => ({ toasts: [...s.toasts.slice(-3), { id, kind, message }] }));
    window.setTimeout(() => {
      set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
    }, 3800);
  },

  dismissToast: (id) =>
    set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),

  hydrate: async () => {
    set({ loading: true });
    try {
      const [
        appInfo,
        daemon,
        config,
        clips,
        trashedClips,
        collections,
        tags,
        storage,
        exportJobs,
        monitors,
        audioDevices,
        competingRecorders,
        macPermissions,
        whisperModels,
      ] = await Promise.all([
        api.getAppInfo(),
        api.getDaemonStatus(),
        api.getConfig(),
        api.listClips(false),
        api.listTrashedClips(),
        api.listCollections(),
        api.listTags(),
        api.storageBreakdown(),
        api.listExportJobs(),
        api.listMonitors(),
        api.listAudioDevices(),
        api.detectCompetingRecorders(),
        api.getMacPermissions(),
        api.listWhisperModels(),
      ]);
      set({
        appInfo,
        daemonConnected: daemon.connected,
        daemonStatus: daemon.status,
        daemonError: daemon.error,
        config,
        clips,
        trashedClips,
        collections,
        tags,
        storage,
        exportJobs,
        monitors,
        audioDevices,
        competingRecorders,
        macPermissions,
        whisperModels,
      });
    } catch (err) {
      get().pushToast('error', `Failed to load studio state: ${String(err)}`);
    } finally {
      set({ loading: false });
    }
  },

  refreshLibrary: async () => {
    try {
      const [clips, trashedClips, collections, tags, storage, exportJobs] = await Promise.all([
        api.listClips(false),
        api.listTrashedClips(),
        api.listCollections(),
        api.listTags(),
        api.storageBreakdown(),
        api.listExportJobs(),
      ]);
      set({ clips, trashedClips, collections, tags, storage, exportJobs });
    } catch (err) {
      get().pushToast('error', `Refresh failed: ${String(err)}`);
    }
  },

  refreshDaemon: async () => {
    try {
      const [daemon, competingRecorders] = await Promise.all([
        api.getDaemonStatus(),
        api.detectCompetingRecorders(),
      ]);
      set({
        daemonConnected: daemon.connected,
        daemonStatus: daemon.status,
        daemonError: daemon.error,
        competingRecorders,
      });
    } catch (err) {
      set({
        daemonConnected: false,
        daemonStatus: null,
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
    const res = await api.pingDaemon();
    if (res.ok) {
      get().pushToast(
        'success',
        `Daemon responded (v${res.daemon_version ?? '?'}, PID ${res.pid ?? '?'})`,
      );
      await get().refreshDaemon();
    } else {
      get().pushToast('error', res.error ?? 'Daemon did not respond.');
    }
  },

  triggerSaveReplay: async () => {
    try {
      const msg = await api.triggerSaveReplay();
      get().pushToast('success', msg);
      await Promise.all([get().refreshDaemon(), get().refreshLibrary()]);
    } catch (err) {
      get().pushToast('error', String(err));
    }
  },

  toggleRecording: async () => {
    try {
      const msg = await api.toggleRecording();
      get().pushToast('info', msg);
      await get().refreshDaemon();
    } catch (err) {
      get().pushToast('error', String(err));
    }
  },

  togglePrivacyMode: async () => {
    const current = get().daemonStatus?.privacy_mode_active ?? false;
    try {
      const msg = await api.setPrivacyMode(!current);
      get().pushToast('info', msg);
      await get().refreshDaemon();
    } catch (err) {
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

  saveConfig: async (next) => {
    try {
      const saved = await api.updateConfig(next);
      set({ config: saved });
      get().pushToast('success', 'Settings saved and synced to daemon.');
      await get().refreshDaemon();
    } catch (err) {
      get().pushToast('error', `Could not save settings: ${String(err)}`);
    }
  },

  dismissMacPostUpdateModal: async () => {
    try {
      if (api.isTauriRuntime()) {
        await api.dismissPostUpdateMarker();
      }
      set((s) => ({
        macPermissions: s.macPermissions
          ? { ...s.macPermissions, post_update_regrant_recommended: false }
          : null,
      }));
    } catch {
      // ignore
    }
  },
}));
