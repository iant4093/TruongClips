import type { CameraDevice } from '../types/ipc';
import { convertFileSrc, invoke, Channel } from '@tauri-apps/api/core';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import type {
  AppConfig,
  AppInfo,
  AudioDeviceSummary,
  AudioPreviewStem,
  BookmarkRecord,
  CaptionSegment,
  CaptureTarget,
  ClipEditPayload,
  ClipEditRecord,
  ClipRecord,
  CollectionRecord,
  CompetingRecorderSummary,
  CustomCaptionFont,
  DaemonConnectionResult,
  ExportJobRecord,
  ExportPreset,
  ImportFolderResult,
  LibrarySearchHit,
  LiveBufferInfo,
  MacPermissionStatus,
  MissingClipsReport,
  MonitorSummary,
  MontageItemInput,
  MontageTransition,
  PingResult,
  RelinkPreview,
  RelinkResult,
  StorageBreakdownEntry,
  TagRecord,
  TranscriptRecord,
  WhisperModelSpec,
} from '../types/ipc';

export const isTauriRuntime = (): boolean =>
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

export function toAssetUrl(filePath: string): string {
  if (!isTauriRuntime()) return filePath;
  return convertFileSrc(filePath);
}

export interface PlaybackTicket {
  token: string;
  revision: string;
  stream: string | null;
  peaks?: number[] | null;
  compact_audio?: boolean;
  shared_audio_reads?: boolean;
}
export const openClipMedia = (clipId: string, expectedPath: string, editor: boolean) =>
  invoke<PlaybackTicket>('open_clip_media', { clipId, expectedPath, editor });
export function mediaUrl(token: string) {
  return convertFileSrc(token, 'tcmedia');
}
export function releaseMedia(token: string) {
  void invoke<void>('release_media', { tokens: [token] }).catch(() => {});
}

export async function pickFolder(title: string): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  const selected = await openDialog({ directory: true, multiple: false, title });
  return typeof selected === 'string' ? selected : null;
}

export interface SaveFileFilter {
  name: string;
  extensions: string[];
}

export async function pickSavePath(
  title: string,
  defaultPath: string,
  filters?: SaveFileFilter[],
): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  return saveDialog({ title, defaultPath, filters });
}

export async function pickOpenFile(
  title: string,
  filters?: SaveFileFilter[],
): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  const selected = await openDialog({ directory: false, multiple: false, title, filters });
  return typeof selected === 'string' ? selected : null;
}

export async function getAppInfo(): Promise<AppInfo> {
  if (!isTauriRuntime()) {
    return {
      name: 'TruongClips',
      version: '0.1.0',
      platform: 'other',
      ipc_endpoint: 'preview-mode',
      releases_url: 'https://github.com/iant4093/TruongClips/releases',
      ffmpeg_available: false,
      ffprobe_available: false,
      whisper_available: false,
      parakeet_available: false,
    };
  }
  return invoke<AppInfo>('get_app_info');
}

export async function getDaemonStatus(): Promise<DaemonConnectionResult> {
  if (!isTauriRuntime()) {
    return { connected: false, status: null, error: 'Running outside Tauri desktop host.' };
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

export const startDaemon = () => invoke<string>('start_daemon');
export const triggerSaveReplay = (tag?: string) =>
  invoke<string>('trigger_save_replay', { tag: tag ?? null });
export const previewCommand = (config: AppConfig, text: string) =>
  invoke<string>('preview_command', { config, text });
export const captureControl = (
  action: 'start' | 'stop' | 'undo' | 'protect' | 'test' | 'test_keys' | 'end_test_keys',
  id?: string,
) => invoke<string>('capture_control', { action, id: id ?? null });
export const toggleRecording = (enabled?: boolean) =>
  invoke<string>('toggle_recording', { enabled: enabled ?? null });
export const setReplayEnabled = (enabled: boolean) =>
  invoke<string>('set_replay_enabled', { enabled });
export const setPrivacyMode = (enabled: boolean) => invoke<string>('set_privacy_mode', { enabled });
export const dropBookmarkLive = (note: string) => invoke<string>('drop_bookmark_live', { note });
export const setCaptureTarget = (target: CaptureTarget) =>
  invoke<string>('set_capture_target', { target });
export const listMonitors = () =>
  isTauriRuntime() ? invoke<MonitorSummary[]>('list_monitors') : Promise.resolve([]);
export const listAudioDevices = () =>
  isTauriRuntime() ? invoke<AudioDeviceSummary[]>('list_audio_devices') : Promise.resolve([]);
export const detectCompetingRecorders = () =>
  isTauriRuntime()
    ? invoke<CompetingRecorderSummary[]>('detect_competing_recorders')
    : Promise.resolve([]);
export const stopCompetingRecorder = (pid: number) =>
  invoke<string>('stop_competing_recorder', { pid });
export const createLiveSnapshot = () => invoke<LiveBufferInfo>('create_live_snapshot');
export type MacPermissionKind = 'screen' | 'audio' | 'microphone' | 'input_monitoring';

export const getMacPermissions = () =>
  isTauriRuntime() ? invoke<MacPermissionStatus>('get_mac_permissions') : Promise.resolve(null);
export const requestMacPermission = (kind: MacPermissionKind) =>
  isTauriRuntime()
    ? invoke<MacPermissionStatus>('request_mac_permission', { kind })
    : Promise.resolve(null);
export const resetMacPermissions = () =>
  isTauriRuntime() ? invoke<MacPermissionStatus>('reset_mac_permissions') : Promise.resolve(null);
export const restartApp = () =>
  isTauriRuntime() ? invoke<void>('restart_app') : Promise.resolve();
export const dismissPostUpdateMarker = () => invoke<void>('dismiss_post_update_marker');

export const getConfig = () =>
  isTauriRuntime() ? invoke<AppConfig>('get_config') : Promise.resolve(null);
export const setLastPage = (page: string | null) =>
  isTauriRuntime() ? invoke<void>('set_last_page', { page }) : Promise.resolve();
export const setCaptionModel = (modelId: string) => invoke<void>('set_caption_model', { modelId });
export const retryCamera = () => invoke<void>('retry_camera');
export const retryMicrophone = (deviceId: string) => invoke<void>('retry_microphone', { deviceId });
export const stopCamera = () => invoke<AppConfig>('stop_camera');
export const updateConfig = (config: AppConfig, preserveFacecam = false) =>
  invoke<AppConfig>('update_config', { config, preserveFacecam });
export const exportPortableConfig = () => invoke<string>('export_portable_config');
export const importPortableConfig = (rawJson: string) =>
  invoke<AppConfig>('import_portable_config', { rawJson });
export const savePortableConfigFile = (outputPath: string) =>
  invoke<string>('save_portable_config_file', { outputPath });
export const loadPortableConfigFile = (inputPath: string) =>
  invoke<AppConfig>('load_portable_config_file', { inputPath });
export const revealInFolder = (path: string) => invoke<void>('reveal_in_folder', { path });

const pageSize = 256;
export async function listClips(
  includeDeleted = false,
  current = () => true,
): Promise<ClipRecord[]> {
  if (!isTauriRuntime()) return [];
  if (includeDeleted) return invoke<ClipRecord[]>('list_clips', { includeDeleted });
  const rows: ClipRecord[] = [];
  while (current()) {
    const last = rows.at(-1);
    const page = await invoke<ClipRecord[]>('list_clips', {
      includeDeleted: false,
      pageSize,
      before: last ? [last.created_at, last.id] : null,
    });
    if (!page.length) break;
    const tail = page[page.length - 1];
    if (last && last.id === tail.id) throw new Error('Library position did not advance.');
    rows.push(...page);
    if (page.length < pageSize) break;
  }
  return rows;
}
export const checkMissingClips = (background = false) =>
  isTauriRuntime()
    ? invoke<MissingClipsReport>('check_missing_clips', { background })
    : Promise.resolve({ missing_count: 0, missing_clip_ids: [], sample_paths: [] });
export const previewRelinkFolder = (folderPath: string) =>
  invoke<RelinkPreview>('preview_relink_folder', { folderPath });
export const applyRelinkFolder = (folderPath: string) =>
  invoke<RelinkResult>('apply_relink_folder', { folderPath });
export const listTrashedClips = () =>
  isTauriRuntime() ? invoke<ClipRecord[]>('list_trashed_clips') : Promise.resolve([]);
export const importFolder = (folderPath: string) =>
  invoke<ImportFolderResult>('import_folder', { folderPath });
export const markClipWatched = (clipId: string) => invoke<boolean>('mark_clip_watched', { clipId });
export const toggleFavorite = (clipId: string) => invoke<boolean>('toggle_favorite', { clipId });
export const clipThumbnail = (clipId: string) =>
  isTauriRuntime() ? invoke<string | null>('clip_thumbnail', { clipId }) : Promise.resolve(null);
export const setCoverFrame = (clipId: string, coverFrameMs: number, revision: string | undefined) =>
  invoke<boolean>('set_cover_frame', { clipId, coverFrameMs, revision });
export const renameClip = (clipId: string, title: string | null) =>
  invoke<boolean>('rename_clip', { clipId, title });
export const softDeleteClip = (clipId: string) => invoke<boolean>('soft_delete_clip', { clipId });
export const trashClips = (ids: string[]) => invoke<string[]>('trash_clips', { ids });
export const restoreClip = (clipId: string) => invoke<boolean>('restore_clip', { clipId });
export const permanentlyDeleteClip = (clipId: string, deleteFileOnDisk = false) =>
  invoke<boolean>('permanently_delete_clip', { clipId, deleteFileOnDisk });
export const emptyTrash = (deleteFilesOnDisk = false) =>
  invoke<number>('empty_trash', { deleteFilesOnDisk });
export const searchLibrary = (query: string, limit = 50) =>
  isTauriRuntime()
    ? invoke<LibrarySearchHit[]>('search_library', { query, limit })
    : Promise.resolve([]);

export const listCollections = () =>
  isTauriRuntime() ? invoke<CollectionRecord[]>('list_collections') : Promise.resolve([]);
export const createCollection = (name: string) =>
  invoke<CollectionRecord>('create_collection', { name });
export const addClipToCollection = (collectionId: string, clipId: string) =>
  invoke<void>('add_clip_to_collection', { collectionId, clipId });
export const listCollectionClipIds = (collectionId: string) =>
  invoke<string[]>('list_collection_clip_ids', { collectionId });
export const listClipCollectionIds = (clipId: string) =>
  isTauriRuntime() ? invoke<string[]>('list_clip_collection_ids', { clipId }) : Promise.resolve([]);
export const renameCollection = (collectionId: string, name: string) =>
  invoke<void>('rename_collection', { collectionId, name });
export const deleteCollection = (collectionId: string) =>
  invoke<void>('delete_collection', { collectionId });
export const removeClipFromCollection = (collectionId: string, clipId: string) =>
  invoke<void>('remove_clip_from_collection', { collectionId, clipId });

export const listTags = () =>
  isTauriRuntime() ? invoke<TagRecord[]>('list_tags') : Promise.resolve([]);
export const upsertTag = (name: string, tagType: 'general' | 'squad') =>
  invoke<TagRecord>('upsert_tag', { name, tagType });
export const tagClip = (clipId: string, tagId: string) =>
  invoke<void>('tag_clip', { clipId, tagId });
export const untagClip = (clipId: string, tagId: string) =>
  invoke<void>('untag_clip', { clipId, tagId });
export const listClipTags = (clipId: string) => invoke<TagRecord[]>('list_clip_tags', { clipId });

export const storageBreakdown = () =>
  isTauriRuntime() ? invoke<StorageBreakdownEntry[]>('storage_breakdown') : Promise.resolve([]);
export const listCleanupCandidates = (olderThanDays: number) =>
  isTauriRuntime()
    ? invoke<ClipRecord[]>('list_cleanup_candidates', { olderThanDays })
    : Promise.resolve([]);

export const getClipEdit = (clipId: string) =>
  invoke<ClipEditRecord | null>('get_clip_edit', { clipId });
export const saveClipEdit = (
  clipId: string,
  edit: ClipEditPayload,
  revision: string,
  segments?: CaptionSegment[],
) => invoke<ClipEditRecord>('save_clip_edit', { clipId, edit, revision, segments });

export const listBookmarks = (clipId: string) =>
  invoke<BookmarkRecord[]>('list_bookmarks', { clipId });
export const addBookmark = (clipId: string, timestampMs: number, note: string) =>
  invoke<BookmarkRecord>('add_bookmark', { clipId, timestampMs, note, source: 'manual' });
export const deleteBookmark = (bookmarkId: string) =>
  invoke<boolean>('delete_bookmark', { bookmarkId });

export const prepareAudioPreviewTracks = (
  clipId: string,
  onPeaks: (peaks: number[]) => void,
  requestId: string,
  mixSingle: boolean,
  token: string,
) => {
  const waveform = new Channel<number[]>();
  waveform.onmessage = onPeaks;
  return invoke<Array<{ track_index: number; key: string }>>('prepare_audio_preview_tracks', {
    clipId,
    waveform,
    requestId,
    mixSingle,
    token,
  }).then((tracks): AudioPreviewStem[] =>
    tracks.map(({ track_index, key }) => ({ track_index, file_path: mediaUrl(token) + '/' + key })),
  );
};
export const cancelAudioPreview = (requestId: string) =>
  invoke<boolean>('cancel_audio_preview', { requestId });
export const grabFrame = (
  clipId: string,
  timestampMs: number,
  outputPath: string,
  revision: string | undefined,
) => invoke<string>('grab_frame', { clipId, timestampMs, outputPath, revision });
export const replaceOriginalLosslessTrim = (
  clipId: string,
  edit: ClipEditPayload,
  smartCut: boolean,
  revision: string | undefined,
) => invoke<string>('replace_original_lossless_trim', { clipId, edit, smartCut, revision });

export const listExportJobs = () =>
  isTauriRuntime() ? invoke<ExportJobRecord[]>('list_export_jobs') : Promise.resolve([]);
export const cancelExport = (requestId: string) => invoke<boolean>('cancel_export', { requestId });
export interface ExportOptions {
  quickShare?: boolean;
  previewOnly?: boolean;
  sourceRevision?: string;
}
type FinishedExport = ExportJobRecord & { stamp?: string | null; playback?: PlaybackTicket | null };
export const sharePreviewUsage = (clear = false) =>
  invoke<{ bytes: number; unused: number }>('share_preview_usage', { clear });
export const keepSharePreview = (token: string, outputPath: string) =>
  invoke<FinishedExport>('keep_share_preview', { token, outputPath });
export const enqueueAndRunExport = (
  requestId: string,
  clipId: string,
  preset: ExportPreset,
  outputPath: string,
  edit: ClipEditPayload,
  report?: (update: number | ExportJobRecord) => void,
  options: ExportOptions = {},
) => {
  const onProgress = report ? new Channel<number | ExportJobRecord>(report) : null;
  return invoke<FinishedExport>('enqueue_and_run_export', {
    ...options,
    requestId,
    clipId,
    preset,
    outputPath,
    edit,
    onProgress,
  });
};
export const previewExportSample = (clipId: string, preset: ExportPreset, edit: ClipEditPayload) =>
  invoke<string>('preview_export_sample', { clipId, preset, edit });

export const stitchMontage = (
  clipIds: string[],
  outputPath: string,
  options?: {
    items?: MontageItemInput[];
    transition?: MontageTransition;
    transitionMs?: number;
    title?: string | null;
  },
) =>
  invoke<string>('stitch_montage', {
    clipIds,
    outputPath,
    items: options?.items ?? null,
    transition: options?.transition ?? null,
    transitionMs: options?.transitionMs ?? null,
    title: options?.title ?? null,
  });

export const listWhisperModels = () =>
  isTauriRuntime() ? invoke<WhisperModelSpec[]>('list_whisper_models') : Promise.resolve([]);
export const downloadWhisperModel = (modelId: string, requestId?: string) =>
  invoke<string>('download_whisper_model', { modelId, requestId: requestId ?? null });
export const cancelCaptions = (requestId: string) =>
  invoke<boolean>('cancel_captions', { requestId });
export const hasCaptions = (clipId: string) => invoke<boolean>('has_captions', { clipId });
export const getTranscript = (clipId: string) =>
  invoke<TranscriptRecord | null>('get_transcript', { clipId });
export const saveTranscript = (clipId: string, segments: CaptionSegment[], revision: string) =>
  invoke<TranscriptRecord>('save_transcript', { clipId, segments, revision });
export const generateCaptions = (
  clipId: string,
  trackIndex: number,
  modelId: string,
  requestId: string,
  revision: string | undefined,
) =>
  invoke<CaptionSegment[]>('generate_captions', {
    clipId,
    trackIndex,
    modelId,
    requestId,
    revision,
  });
export const listCustomCaptionFonts = () =>
  isTauriRuntime() ? invoke<CustomCaptionFont[]>('list_custom_caption_fonts') : Promise.resolve([]);
export const importCaptionFont = (sourcePath: string) =>
  invoke<CustomCaptionFont>('import_caption_font', { sourcePath });
export const deleteCustomCaptionFont = (fontId: string) =>
  invoke<void>('delete_custom_caption_font', { fontId });
export const clipboardRevision = () => invoke<number | null>('clipboard_revision');
export const discordCopyPath = (gameName: string) =>
  invoke<string>('discord_copy_path', { gameName });
export const copyFileToClipboard = (path: string, expected?: number, stamp?: string) =>
  invoke<void>('copy_file_to_clipboard', {
    path,
    expected: expected ?? null,
    ...(stamp ? { stamp } : {}),
  });

export const listCameras = () => invoke<CameraDevice[]>('list_cameras');
export const testCamera = (device: CameraDevice) => invoke<ArrayBuffer>('test_camera', { device });
export const facecamSource = (clipId: string) =>
  invoke<PlaybackTicket | null>('facecam_source', { clipId });
