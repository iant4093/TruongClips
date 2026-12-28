pub mod commands;
pub mod config;
pub mod db;
pub mod error_log;
pub mod facecam;
pub mod ipc;
pub mod layout;
pub mod media_revision;
pub mod naming;
pub mod timeline;
pub mod types;

pub use config::{AppConfig, ConfigError};
pub use db::{
    BookmarkRecord, ClipEditRecord, ClipRecord, CollectionRecord, Database, DbError,
    ExportJobRecord, GameProfileRecord, LibrarySearchHit, NewClip, TagRecord, TranscriptRecord,
};
pub use ipc::{
    default_ipc_endpoint, read_frame, write_frame, AudioDeviceSummary, BufferStatus,
    CompetingRecorderSummary, DaemonStatus, GpuCapabilities, HealthSnapshot, IpcError, IpcRequest,
    IpcResponse, LiveBufferInfo, MonitorSummary, RecorderState, IPC_PROTOCOL_VERSION,
    MAX_IPC_FRAME_BYTES,
};
pub use naming::{normalize_clip_path, render_clip_path, sanitize_filename_segment, NamingContext};
pub use types::{
    AudioCodec, AudioTrackRole, BufferMode, CaptionSegment, CaptionStyle, CaptionWord,
    CaptureTarget, ClipEditPayload, ClipHealth, ClipTrackMeta, CropPreset, CropSettings,
    DuckingSettings, EncoderBackend, ExportPreset, MacPermissionStatus, PlatformKind,
    StorageBreakdownEntry, TccGrantState, TimeRangeMs, TrackEditSettings, VideoCodec,
    MIX_TRACK_NAME,
};
