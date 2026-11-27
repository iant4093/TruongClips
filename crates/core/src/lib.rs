pub mod config;
pub mod db;
pub mod ipc;
pub mod naming;
pub mod types;

pub use config::{AppConfig, ConfigError};
pub use db::{
    BookmarkRecord, ClipEditRecord, ClipRecord, CollectionRecord, Database, DbError,
    ExportJobRecord, GameProfileRecord, LibrarySearchHit, NewClip, TagRecord, TranscriptRecord,
};
pub use ipc::{
    default_ipc_endpoint, read_frame, write_frame, BufferStatus, DaemonStatus, GpuCapabilities,
    HealthSnapshot, IpcError, IpcRequest, IpcResponse, LiveBufferInfo, RecorderState,
    IPC_PROTOCOL_VERSION, MAX_IPC_FRAME_BYTES,
};
pub use naming::{render_clip_path, sanitize_filename_segment, NamingContext};
pub use types::{
    AudioCodec, AudioTrackRole, BufferMode, CaptureTarget, ClipHealth, ClipTrackMeta,
    EncoderBackend, ExportPreset, PlatformKind, VideoCodec,
};
