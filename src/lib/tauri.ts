import { invoke } from '@tauri-apps/api/core';
import type {
  AppConfig,
  AppInfo,
  ClipRecord,
  DaemonConnectionResult,
  PingResult,
} from '../types/ipc';

export const isTauriRuntime = (): boolean =>
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

export async function getAppInfo(): Promise<AppInfo> {
  if (!isTauriRuntime()) {
    return {
      name: 'TruongClips',
      version: '0.1.0',
      platform: 'other',
      ipc_endpoint: 'preview-mode',
      releases_url: 'https://github.com/iant4093/TruongClips/releases',
    };
  }
  return invoke<AppInfo>('get_app_info');
}

export async function getDaemonStatus(): Promise<DaemonConnectionResult> {
  if (!isTauriRuntime()) {
    return {
      connected: false,
      status: null,
      error: 'Running outside Tauri desktop host.',
    };
  }
  return invoke<DaemonConnectionResult>('get_daemon_status');
}

export async function pingDaemon(): Promise<PingResult> {
  if (!isTauriRuntime()) {
    return {
      ok: false,
      daemon_version: null,
      pid: null,
      error: 'Running outside Tauri desktop host.',
    };
  }
  return invoke<PingResult>('ping_daemon');
}

export async function triggerSaveReplay(tag?: string): Promise<string> {
  return invoke<string>('trigger_save_replay', { tag: tag ?? null });
}

export async function toggleRecording(): Promise<string> {
  return invoke<string>('toggle_recording');
}

export async function setPrivacyMode(enabled: boolean): Promise<string> {
  return invoke<string>('set_privacy_mode', { enabled });
}

export async function getConfig(): Promise<AppConfig | null> {
  if (!isTauriRuntime()) return null;
  return invoke<AppConfig>('get_config');
}

export async function updateConfig(config: AppConfig): Promise<AppConfig> {
  return invoke<AppConfig>('update_config', { config });
}

export async function listClips(includeDeleted = false): Promise<ClipRecord[]> {
  if (!isTauriRuntime()) return [];
  return invoke<ClipRecord[]>('list_clips', { includeDeleted });
}
