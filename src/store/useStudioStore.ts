import { create } from 'zustand';
import * as api from '../lib/tauri';
import type { AppConfig, AppInfo, ClipRecord, DaemonStatus } from '../types/ipc';

export type StudioView = 'library' | 'live' | 'exports' | 'trash' | 'settings';

export interface ToastItem {
  id: number;
  kind: 'info' | 'success' | 'error';
  message: string;
}

interface StudioState {
  activeView: StudioView;
  appInfo: AppInfo | null;
  daemonConnected: boolean;
  daemonStatus: DaemonStatus | null;
  daemonError: string | null;
  config: AppConfig | null;
  clips: ClipRecord[];
  loading: boolean;
  toasts: ToastItem[];

  setActiveView: (view: StudioView) => void;
  pushToast: (kind: ToastItem['kind'], message: string) => void;
  dismissToast: (id: number) => void;
  hydrate: () => Promise<void>;
  refreshDaemon: () => Promise<void>;
  pingDaemon: () => Promise<void>;
  triggerSaveReplay: () => Promise<void>;
  toggleRecording: () => Promise<void>;
  togglePrivacyMode: () => Promise<void>;
  saveConfig: (next: AppConfig) => Promise<void>;
}

let nextToastId = 1;

export const useStudioStore = create<StudioState>((set, get) => ({
  activeView: 'library',
  appInfo: null,
  daemonConnected: false,
  daemonStatus: null,
  daemonError: null,
  config: null,
  clips: [],
  loading: false,
  toasts: [],

  setActiveView: (view) => set({ activeView: view }),

  pushToast: (kind, message) => {
    const id = nextToastId++;
    set((s) => ({ toasts: [...s.toasts.slice(-3), { id, kind, message }] }));
    window.setTimeout(() => {
      set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
    }, 3600);
  },

  dismissToast: (id) =>
    set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),

  hydrate: async () => {
    set({ loading: true });
    try {
      const [appInfo, daemon, config, clips] = await Promise.all([
        api.getAppInfo(),
        api.getDaemonStatus(),
        api.getConfig(),
        api.listClips(false),
      ]);
      set({
        appInfo,
        daemonConnected: daemon.connected,
        daemonStatus: daemon.status,
        daemonError: daemon.error,
        config,
        clips,
      });
    } catch (err) {
      get().pushToast('error', `Failed to load studio state: ${String(err)}`);
    } finally {
      set({ loading: false });
    }
  },

  refreshDaemon: async () => {
    try {
      const daemon = await api.getDaemonStatus();
      set({
        daemonConnected: daemon.connected,
        daemonStatus: daemon.status,
        daemonError: daemon.error,
      });
    } catch (err) {
      set({
        daemonConnected: false,
        daemonStatus: null,
        daemonError: String(err),
      });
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
      await get().refreshDaemon();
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
}));
