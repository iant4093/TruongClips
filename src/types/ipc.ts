export type PlatformKind = 'windows' | 'mac_os' | 'other';
export type VideoCodec = 'hevc' | 'h264' | 'av1';
export type AudioCodec = 'aac' | 'opus';
export type EncoderBackend = 'nvenc' | 'amf' | 'qsv' | 'video_toolbox' | 'svt_av1' | 'x264';
export type BufferMode = 'ram_only' | 'crash_safe_disk';
export type RecorderState =
  | 'idle'
  | 'buffering'
  | 'recording_session'
  | 'paused_afk'
  | 'paused_sensitive_window'
  | 'paused_low_disk';

export type ExportPreset =
  | 'discord10_mb'
  | 'discord25_mb'
  | 'discord50_mb'
  | 'original_quality'
  | 'gif'
  | 'animated_webp'
  | 'audio_mp3'
  | 'audio_wav'
  | 'lossless_smart_cut'
  | 'lossless_keyframe_copy';

export type CropPreset =
  | 'none'
  | 'zoom16x9'
  | 'vertical9x16_center'
  | 'vertical9x16_left'
  | 'vertical9x16_right'
  | 'custom';

export type CaptureTarget =
  | { kind: 'active_game_or_display' }
  | { kind: 'monitor'; id: string; name: string }
  | { kind: 'window'; handle_id: number; title: string };

export interface BufferStatus {
  mode: BufferMode;
  buffered_secs: number;
  target_secs: number;
  memory_bytes: number;
  disk_bytes: number;
}

export interface HealthSnapshot {
  dropped_frames: number;
  avg_fps: number;
  encoded_fps?: number | null;
  recording_encoded_fps?: number | null;
  reconnecting?: boolean;
  recording_reconnecting?: boolean;
  recording_interrupted?: boolean;
  native_capture?: boolean | null;
  display_missing?: boolean;
  capture_color?: 'sdr' | 'hdr' | 'hdr_to_sdr' | null;
  capture_retrying?: boolean;
  active_mic_id?: string | null;
  fps_measured?: boolean;
  recording_fps?: number | null;
  recording_stalled?: boolean;
  recent_low_fps?: number | null;
  duplicated_frames?: number;
  capture_stalled?: boolean;
  encoder_load_pct: number | null;
  active_encoder: EncoderBackend | null;
  active_codec: VideoCodec | null;
  on_battery: boolean;
  sleep_guard_active: boolean;
  silent_mic_warning: boolean;
}

export interface GpuCapabilities {
  adapter_name: string;
  available_backends: EncoderBackend[];
  supported_codecs: VideoCodec[];
  software_fallback_only: boolean;
}

export interface MonitorSummary {
  id: string;
  name: string;
  width: number;
  height: number;
  offset_x?: number;
  offset_y?: number;
  refresh_hz: number;
  is_primary: boolean;
}

export interface AudioDeviceSummary {
  id: string;
  name: string;
  is_default: boolean;
  is_input: boolean;
  is_bluetooth_hfp: boolean;
}

export interface CompetingRecorderSummary {
  name: string;
  process_name: string;
  pid: number;
}

export type CaptureCommand = {
  name: string;
  enabled: boolean;
  phrases: string[];
  shortcut: string;
  action: 'replay' | 'undo' | 'bookmark' | 'start' | 'stop' | 'mute';
  before_secs: number;
  after_secs: number;
  offset_secs: number;
  favorite: boolean;
  collection_id: string | null;
};

export interface SaveStatus {
  id: string;
  game: string;
  created_ms: number;
  session: boolean;
  phase:
    | 'collecting'
    | 'preparing'
    | 'queued'
    | 'saving'
    | 'finishing'
    | 'finishing_facecam'
    | 'indexing'
    | 'ready'
    | 'failed'
    | 'canceled';
  requested_secs: number;
  wait_ms: number;
  progress_pct?: number | null;
  remaining_ms: number;
  can_undo: boolean;
  clip_id: string | null;
  file_path: string | null;
  detail: string | null;
}
export interface CameraDevice {
  id: string;
  name: string;
}

export interface FacecamConfig {
  device: CameraDevice | null;
  replay: boolean;
  recording: boolean;
}

export interface FacecamStatus {
  state: 'off' | 'starting' | 'live' | 'stopping' | 'unavailable';
  spool_bytes?: number;
  input_fps?: number | null;
  recording_ended?: boolean;
  replay: boolean;
  recording: boolean;
  message: string | null;
}

export interface FacecamEdit {
  visible: boolean;
  x: number;
  y: number;
  width: number;
  sync_ms: number;
  mirror: boolean;
}

export interface CameraTrack {
  id: string;
  offset_ms: number;
  duration_ms: number;
  bytes: number;
}

export interface DaemonStatus {
  facecam?: FacecamStatus;
  saves?: SaveStatus[];
  recording_secs?: number | null;
  recording_bytes?: number;
  recording_transition?: boolean;
  replay_pause?: string | null;
  shortcut_states?: Record<string, 'registered' | 'fallback' | 'conflict' | 'unavailable'>;
  shortcut_test?: [number, string | null] | null;
  voice_test?: [number, string | null] | null;
  voice_test_level?: number | null;
  protocol_version: number;
  daemon_version: string;
  pid: number;
  platform: PlatformKind;
  uptime_secs: number;
  state: RecorderState;
  active_game: string | null;
  game_in_foreground?: boolean;
  capture_target: CaptureTarget;
  privacy_mode_active: boolean;
  buffer: BufferStatus;
  health: HealthSnapshot;
  gpu: GpuCapabilities;
  competing_recorders: CompetingRecorderSummary[];
  /** Clips the daemon has saved to the library since it started (absent on older daemons). */
  clips_saved?: number;
  recovered_clips?: number;
  voice_trigger?: string | null;
  replay_enabled?: boolean;
  saving_replay?: boolean;
  screen_permission_missing?: boolean;
}

export interface LiveBufferInfo {
  available: boolean;
  snapshot_path: string | null;
  buffered_secs: number;
  packet_count: number;
}

export interface MacPermissionStatus {
  screen_recording: 'granted' | 'denied_or_stale' | 'not_applicable';
  system_audio: 'granted' | 'denied_or_stale' | 'not_applicable';
  microphone: 'granted' | 'denied_or_stale' | 'not_applicable';
  input_monitoring?: 'granted' | 'denied_or_stale' | 'not_applicable';
  post_update_regrant_recommended: boolean;
  screen_settings_url: string;
  audio_settings_url: string;
  mic_settings_url: string;
  input_monitoring_settings_url?: string;
}

export interface AppInfo {
  name: string;
  version: string;
  platform: PlatformKind;
  ipc_endpoint: string;
  releases_url: string;
  ffmpeg_available: boolean;
  ffprobe_available: boolean;
  whisper_available?: boolean;
  parakeet_available?: boolean;
  default_cache_dir?: string;
}

export interface DaemonConnectionResult {
  connected: boolean;
  status: DaemonStatus | null;
  error: string | null;
}

export interface PingResult {
  ok: boolean;
  daemon_version: string | null;
  pid: number | null;
  error: string | null;
}

export interface ImportFolderResult {
  scanned: number;
  imported: number;
  skipped_existing: number;
}

export interface MissingClipsReport {
  missing_cameras?: number;
  missing_count: number;
  missing_clip_ids: string[];
  sample_paths: string[];
}

export interface RelinkMatchItem {
  clip_id: string;
  label: string;
  old_path: string;
  new_path: string;
}

export interface RelinkPreview {
  incomplete_pairs?: number;
  folder_path: string;
  total_missing: number;
  matched_count: number;
  sample_matches: RelinkMatchItem[];
}

export interface RelinkResult {
  relinked_count: number;
  still_missing_count: number;
}

export interface ClipTrackMeta {
  index: number;
  role: 'game' | 'voice' | 'music' | 'mic' | 'system_other' | 'mix';
  label: string;
  codec: AudioCodec;
  sample_rate_hz: number;
  channels: number;
}

export interface AudioPreviewStem {
  track_index: number;
  file_path: string;
}

export interface ClipRecord {
  id: string;
  file_path: string;
  drive_uuid: string | null;
  game_name: string;
  session_id: string | null;
  created_at: number;
  duration_ms: number;
  width: number;
  height: number;
  fps: number;
  codec: string;
  is_hdr: boolean;
  file_size_bytes: number;
  cover_frame_ms: number | null;
  tracks_json: string;
  health_json: string;
  watched_at: number | null;
  is_favorite: boolean;
  deleted_at: number | null;
  title?: string | null;
}

export interface TimeRangeMs {
  start_ms: number;
  end_ms: number;
}

export interface TrackEditSettings {
  track_index: number;
  volume: number;
  muted: boolean;
  sync_offset_ms: number;
  fade_in_ms: number;
  fade_out_ms: number;
  spot_mutes: TimeRangeMs[];
}

export interface CropSettings {
  preset: CropPreset;
  x: number;
  y: number;
  width: number;
  height: number;
  zoom: number;
}

export interface DuckingSettings {
  enabled: boolean;
  trigger_track_index: number;
  target_track_index: number;
  attenuation_db: number;
}

export type BuiltinCaptionFontId = 'sans' | 'impact' | 'rounded' | 'serif' | 'mono' | 'playful';
export type CaptionFontId = BuiltinCaptionFontId | `custom:${string}`;
export type CaptionStyle = 'classic' | 'highlight' | 'pop' | 'pill';

export interface CustomCaptionFont {
  id: `custom:${string}`;
  family: string;
  file_path: string;
}

export interface ClipEditPayload {
  trim_start_ms: number;
  trim_end_ms: number | null;
  middle_cuts: TimeRangeMs[];
  tracks: TrackEditSettings[];
  crop: CropSettings;
  facecam?: FacecamEdit;
  auto_normalize_lufs: number | null;
  ducking: DuckingSettings;
  hdr_to_sdr: boolean;
  burn_captions: boolean;
  caption_font?: CaptionFontId;
  caption_style?: CaptionStyle;
}

export interface ClipEditRecord {
  clip_id: string;
  trim_start_ms: number;
  trim_end_ms: number | null;
  middle_cuts_json: string;
  track_settings_json: string;
  crop_json: string;
  updated_at: number;
}

export interface BookmarkRecord {
  id: string;
  clip_id: string;
  timestamp_ms: number;
  note: string;
  source: string;
}

export interface CaptionWord {
  text: string;
  start_ms: number;
  end_ms: number;
}

export interface CaptionSegment {
  id: number;
  start_ms: number;
  end_ms: number;
  text: string;
  words?: CaptionWord[];
}

export interface TranscriptRecord {
  clip_id: string;
  segments_json: string;
  full_text: string;
  updated_at: number;
}

export interface CollectionRecord {
  id: string;
  name: string;
  created_at: number;
  clip_count?: number;
}

export interface TagRecord {
  id: string;
  name: string;
  tag_type: string;
}

export interface LibrarySearchHit {
  clip_id: string;
  source_kind: string;
  snippet: string;
}

export interface MontageItemInput {
  clip_id: string;
  trim_start_ms?: number | null;
  trim_end_ms?: number | null;
}

export type MontageTransition = 'cut' | 'crossfade';

export interface StorageBreakdownEntry {
  game_name: string;
  clip_count: number;
  total_bytes: number;
}

export interface ExportJobRecord {
  id: string;
  clip_id: string;
  preset: string;
  output_path: string;
  status: string;
  progress_pct: number;
  error_message: string | null;
  created_at: number;
  updated_at: number;
}

export type CaptionEngine = 'whisper' | 'parakeet';

export interface WhisperModelSpec {
  id: string;
  engine?: CaptionEngine;
  label: string;
  size_mb: number;
  filename: string;
  download_url: string;
  multilingual: boolean;
  installed: boolean;
}

export interface AppConfig {
  facecam?: FacecamConfig;
  schema_version: number;
  last_page?: string | null;
  output_dir: string;
  naming_template: string;
  separate_recordings?: boolean;
  recording_name?: string;
  nvidia_folder_structure: boolean;
  trash_retention_days: number;
  recording: {
    width: number;
    height: number;
    fps: number;
    cqp: number;
    codec_preference: VideoCodec[];
    hdr_enabled: boolean;
    hdr_auto_tonemap?: boolean;
    gpu_downscale: boolean;
    capture_target: CaptureTarget;
  };
  buffer: {
    enabled?: boolean;
    mode: BufferMode;
    duration_secs: number;
    ram_cap_mb: number;
    disk_segment_secs: number;
    low_disk_threshold_gb: number;
    post_exit_grace_secs: number;
    cache_dir?: string | null;
    max_disk_cache_mb?: number;
  };
  audio: {
    codec: AudioCodec;
    bitrate_kbps: number;
    mic_device_id: string | null;
    mic_soft_limiter: boolean;
    include_system_catchall: boolean;
    privacy_mode_active: boolean;
    voice_apps: string[];
    music_apps: string[];
  };
  hotkeys: {
    commands?: CaptureCommand[];
    undo_seconds?: number;
    save_replay: string;
    toggle_recording: string;
    drop_bookmark: string;
    toggle_privacy_mode: string;
  };
  daemon: {
    autostart: boolean;
    startup_delay_secs: number;
    idle_afk_pause_mins: number;
    sensitive_window_auto_pause: boolean;
    sensitive_window_blacklist: string[];
    audio_chimes_enabled: boolean;
    borderless_toast_enabled: boolean;
    borderless_toast_secs?: number;
    prevent_sleep_while_active: boolean;
    close_to_tray?: boolean;
  };
  export: {
    discord_default_target_mb: number;
    strip_metadata_on_share: boolean;
    pause_queue_on_game_launch: boolean;
    smart_cut_default: boolean;
  };
  ai: {
    whisper_model: string;
    wake_word_enabled: boolean;
    wake_word_phrase: string;
    wake_word_post_secs?: number;
  };
}
