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
  encoder_load_pct: number | null;
  active_encoder: EncoderBackend | null;
  active_codec: VideoCodec | null;
  on_battery: boolean;
  sleep_guard_active: boolean;
}

export interface GpuCapabilities {
  adapter_name: string;
  available_backends: EncoderBackend[];
  supported_codecs: VideoCodec[];
  software_fallback_only: boolean;
}

export interface DaemonStatus {
  protocol_version: number;
  daemon_version: string;
  pid: number;
  platform: PlatformKind;
  uptime_secs: number;
  state: RecorderState;
  active_game: string | null;
  privacy_mode_active: boolean;
  buffer: BufferStatus;
  health: HealthSnapshot;
  gpu: GpuCapabilities;
}

export interface AppInfo {
  name: string;
  version: string;
  platform: PlatformKind;
  ipc_endpoint: string;
  releases_url: string;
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
}

export interface AppConfig {
  schema_version: number;
  output_dir: string;
  naming_template: string;
  nvidia_folder_structure: boolean;
  trash_retention_days: number;
  recording: {
    width: number;
    height: number;
    fps: number;
    cqp: number;
    codec_preference: VideoCodec[];
    hdr_enabled: boolean;
    gpu_downscale: boolean;
    capture_target:
      | { kind: 'active_game_or_display' }
      | { kind: 'monitor'; id: string; name: string }
      | { kind: 'window'; handle_id: number; title: string };
  };
  buffer: {
    mode: BufferMode;
    duration_secs: number;
    ram_cap_mb: number;
    disk_segment_secs: number;
    low_disk_threshold_gb: number;
    post_exit_grace_secs: number;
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
    prevent_sleep_while_active: boolean;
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
  };
}
