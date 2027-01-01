use crate::timeline::{remap_captions, EditTimeline};
use crate::types::{CaptionSegment, ClipEditPayload, StorageBreakdownEntry};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

mod recovery;
pub use recovery::file_identity;

pub const LATEST_SCHEMA_VERSION: i64 = 6;
/// Finished export jobs kept in the Exports list.
const MAX_EXPORT_JOB_HISTORY: i64 = 300;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("The file or library entry changed. Check the recording folder.")]
    CaptureConflict,
    #[error("Library error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Couldn't open the library: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipRecord {
    pub id: String,
    pub file_path: String,
    pub drive_uuid: Option<String>,
    pub game_name: String,
    pub session_id: Option<String>,
    pub created_at: i64,
    pub duration_ms: i64,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub codec: String,
    pub is_hdr: bool,
    pub file_size_bytes: i64,
    pub cover_frame_ms: Option<i64>,
    pub tracks_json: String,
    pub health_json: String,
    pub watched_at: Option<i64>,
    pub is_favorite: bool,
    pub deleted_at: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SaveOptions {
    pub job_id: String,
    pub favorite: bool,
    pub collection_id: Option<String>,
    /// Added to queued saves after the original v2 tuple format.
    #[serde(default)]
    pub file_identity: Option<String>,
    #[serde(default)]
    pub undone_at: Option<i64>,
    /// The saved file is real, but its first probe failed. Bookmark times
    /// in this pending receipt are ages measured backwards from the end.
    #[serde(default)]
    pub needs_probe: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewClip {
    pub file_path: String,
    pub drive_uuid: Option<String>,
    pub game_name: String,
    pub session_id: Option<String>,
    pub created_at: i64,
    pub duration_ms: i64,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub codec: String,
    pub is_hdr: bool,
    pub file_size_bytes: i64,
    pub tracks_json: String,
    pub health_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipEditRecord {
    pub clip_id: String,
    pub trim_start_ms: i64,
    pub trim_end_ms: Option<i64>,
    pub middle_cuts_json: String,
    pub track_settings_json: String,
    pub crop_json: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookmarkRecord {
    pub id: String,
    pub clip_id: String,
    pub timestamp_ms: i64,
    pub note: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    pub clip_id: String,
    pub segments_json: String,
    pub full_text: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CollectionRecord {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    /// Clips in the collection that are not in Recently Deleted.
    #[serde(default)]
    pub clip_count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagRecord {
    pub id: String,
    pub name: String,
    pub tag_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GameProfileRecord {
    pub exe_or_bundle_id: String,
    pub display_name: String,
    pub capture_mode: String,
    pub bitrate_cqp: i32,
    pub fps: i32,
    pub downscale_res: Option<String>,
    pub buffer_mode: String,
    pub audio_rules_json: String,
    pub blacklisted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportJobRecord {
    pub id: String,
    pub clip_id: String,
    pub preset: String,
    pub output_path: String,
    pub status: String,
    pub progress_pct: f64,
    pub error_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibrarySearchHit {
    pub clip_id: String,
    pub source_kind: String,
    pub snippet: String,
}

pub struct Database {
    conn: Connection,
}

fn map_clip_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipRecord> {
    Ok(ClipRecord {
        id: row.get(0)?,
        file_path: row.get(1)?,
        drive_uuid: row.get(2)?,
        game_name: row.get(3)?,
        session_id: row.get(4)?,
        created_at: row.get(5)?,
        duration_ms: row.get(6)?,
        width: row.get(7)?,
        height: row.get(8)?,
        fps: row.get(9)?,
        codec: row.get(10)?,
        is_hdr: row.get::<_, i32>(11)? != 0,
        file_size_bytes: row.get(12)?,
        cover_frame_ms: row.get(13)?,
        tracks_json: row.get(14)?,
        health_json: row.get(15)?,
        watched_at: row.get(16)?,
        is_favorite: row.get::<_, i32>(17)? != 0,
        deleted_at: row.get(18)?,
        title: row.get(19)?,
    })
}

/// Converts arbitrary user search text into a safe FTS5 MATCH expression so punctuation,
/// hyphens, quotes, colons, or boolean operators can never cause FTS5 syntax errors.
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter_map(|word| {
            let cleaned: String = word.chars().filter(|c| !c.is_control()).collect();
            let trimmed = cleaned.trim();
            if trimmed.is_empty() || !trimmed.chars().any(|c| c.is_alphanumeric()) {
                return None;
            }
            let escaped = trimmed.replace('"', "\"\"");
            Some(format!("\"{escaped}\"*"))
        })
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

fn sanitize_fps(fps: f64) -> f64 {
    if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        0.0
    }
}

impl Database {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        Self::open_with_timeout(path, 8000)
    }

    // The recorder has a durable retry queue. A busy editor must not hold up
    // the replay writer for several consecutive eight-second timeouts.
    pub fn open_for_capture(path: &Path) -> Result<Self, DbError> {
        Self::open_with_timeout(path, 350)
    }

    fn open_with_timeout(path: &Path, timeout_ms: u64) -> Result<Self, DbError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.configure_pragmas(false, timeout_ms)?;
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.configure_pragmas(true, 8000)?;
        db.migrate()?;
        Ok(db)
    }

    /// Executes `f` inside a `BEGIN IMMEDIATE` transaction with an RAII rollback guard so
    /// closure errors, `COMMIT;` failures (`SQLITE_BUSY`/`SQLITE_IOERR`), and panics never
    /// leak an open transaction on the shared connection.
    fn with_immediate_tx<T, F>(&self, f: F) -> Result<T, DbError>
    where
        F: FnOnce() -> Result<T, DbError>,
    {
        self.conn.execute_batch("BEGIN IMMEDIATE;")?;
        struct RollbackGuard<'a>(&'a Connection, bool);
        impl Drop for RollbackGuard<'_> {
            fn drop(&mut self) {
                if !self.1 && !self.0.is_autocommit() {
                    let _ = self.0.execute_batch("ROLLBACK;");
                }
            }
        }
        let mut guard = RollbackGuard(&self.conn, false);
        let val = f()?;
        self.conn.execute_batch("COMMIT;")?;
        guard.1 = true;
        Ok(val)
    }

    fn configure_pragmas(&self, in_memory: bool, timeout_ms: u64) -> Result<(), DbError> {
        // Set busy_timeout FIRST so concurrent daemon/UI opens wait instead of throwing SQLITE_BUSY.
        self.conn
            .busy_timeout(std::time::Duration::from_millis(timeout_ms))?;
        self.conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;",
        )?;
        if !in_memory {
            let current_mode: String = self
                .conn
                .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
                .unwrap_or_default();
            if !current_mode.eq_ignore_ascii_case("wal") {
                // Switching DELETE -> WAL can transiently return SQLITE_BUSY immediately on a
                // shared-to-exclusive lock-upgrade race without consulting busy_timeout.
                let mut last_err = None;
                for attempt in 0..8u64 {
                    match self
                        .conn
                        .query_row("PRAGMA journal_mode = WAL;", [], |row| {
                            row.get::<_, String>(0)
                        }) {
                        Ok(_) => {
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            last_err = Some(err);
                            std::thread::sleep(std::time::Duration::from_millis(
                                15 * (attempt + 1),
                            ));
                        }
                    }
                }
                if let Some(err) = last_err {
                    return Err(DbError::from(err));
                }
            }
        }
        Ok(())
    }

    pub fn journal_mode(&self) -> Result<String, DbError> {
        Ok(self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?)
    }

    pub fn schema_version(&self) -> Result<i64, DbError> {
        let version: Option<i64> = self
            .conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .optional()?
            .flatten();
        Ok(version.unwrap_or(0))
    }

    fn migrate(&self) -> Result<(), DbError> {
        // Fast read-only check so daemon/UI opens don't take a write lock when schema is current.
        let existing_ver = self.schema_version().unwrap_or(0);
        if existing_ver > LATEST_SCHEMA_VERSION {
            return Err(DbError::InvalidInput(format!(
                "This library was made by a newer TruongClips (version {existing_ver}, this one reads {LATEST_SCHEMA_VERSION}). Update TruongClips."
            )));
        }
        if existing_ver == LATEST_SCHEMA_VERSION {
            return Ok(());
        }
        self.with_immediate_tx(|| {
            self.conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (
                    version INTEGER PRIMARY KEY,
                    applied_at INTEGER NOT NULL
                );",
            )?;

            let mut current = self.schema_version()?;
            if current > LATEST_SCHEMA_VERSION {
                return Err(DbError::InvalidInput(format!(
                    "This library was made by a newer TruongClips (version {current}, this one reads {LATEST_SCHEMA_VERSION}). Update TruongClips."
                )));
            }
            if current < 1 {
                self.conn.execute_batch(MIGRATION_V1)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (1, strftime('%s','now'))",
                    [],
                )?;
                current = 1;
            }
            if current < 2 {
                self.conn.execute_batch(MIGRATION_V2)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (2, strftime('%s','now'))",
                    [],
                )?;
                current = 2;
            }
            if current < 3 {
                self.conn.execute_batch(MIGRATION_V3)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (3, strftime('%s','now'))",
                    [],
                )?;
                current = 3;
            }
            if current < 4 {
                self.conn.execute_batch(MIGRATION_V4)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (4, strftime('%s','now'))",
                    [],
                )?;
                current = 4;
            }
            if current < 5 {
                self.conn.execute_batch(MIGRATION_V5)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (5, strftime('%s','now'))",
                    [],
                )?;
                current = 5;
            }
            if current < 6 {
                self.conn.execute_batch(MIGRATION_V6)?;
                self.conn.execute(
                    "INSERT INTO schema_migrations (version, applied_at) VALUES (6, strftime('%s','now'))",
                    [],
                )?;
            }
            Ok(())
        })
    }

    pub fn wal_checkpoint_truncate(&self) -> Result<(), DbError> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    pub fn reset_stuck_export_jobs(&self, now_ts: i64) -> Result<usize, DbError> {
        let updated = self.conn.execute(
            "UPDATE export_jobs
             SET status = 'failed',
                 error_message = 'Stopped because TruongClips closed.',
                 updated_at = ?1
             WHERE status IN ('running', 'queued', 'paused')",
            params![now_ts],
        )?;
        Ok(updated)
    }

    pub fn insert_clip(&self, clip: &NewClip) -> Result<ClipRecord, DbError> {
        self.with_immediate_tx(|| {
            if self.path_exists_in_db(&clip.file_path)? {
                return Err(DbError::InvalidInput(format!(
                    "That clip is already in your library: {}",
                    clip.file_path
                )));
            }
            let id = Uuid::new_v4().to_string();
            let safe_fps = sanitize_fps(clip.fps);
            self.conn.execute(
                "INSERT INTO clips (
                    id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?15, NULL, 0, NULL)",
                params![
                    id,
                    clip.file_path,
                    clip.drive_uuid,
                    clip.game_name,
                    clip.session_id,
                    clip.created_at,
                    clip.duration_ms.max(0),
                    clip.width.max(0),
                    clip.height.max(0),
                    safe_fps,
                    clip.codec,
                    i32::from(clip.is_hdr),
                    clip.file_size_bytes.max(0),
                    clip.tracks_json,
                    clip.health_json,
                ],
            )?;
            Ok(ClipRecord {
                id,
                file_path: clip.file_path.clone(),
                drive_uuid: clip.drive_uuid.clone(),
                game_name: clip.game_name.clone(),
                session_id: clip.session_id.clone(),
                created_at: clip.created_at,
                duration_ms: clip.duration_ms.max(0),
                width: clip.width.max(0),
                height: clip.height.max(0),
                fps: safe_fps,
                codec: clip.codec.clone(),
                is_hdr: clip.is_hdr,
                file_size_bytes: clip.file_size_bytes.max(0),
                cover_frame_ms: None,
                tracks_json: clip.tracks_json.clone(),
                health_json: clip.health_json.clone(),
                watched_at: None,
                is_favorite: false,
                deleted_at: None,
                title: None,
            })
        })
    }

    fn path_exists_in_db(&self, file_path: &str) -> Result<bool, DbError> {
        Ok(self.find_clip_id_by_path(file_path)?.is_some())
    }

    pub fn find_clip_id_by_path(&self, file_path: &str) -> Result<Option<String>, DbError> {
        #[cfg(target_os = "windows")]
        {
            self.conn
                .query_row(
                    "SELECT id FROM clips WHERE LOWER(REPLACE(file_path, '/', '\\')) = LOWER(REPLACE(?1, '/', '\\')) LIMIT 1",
                    params![file_path],
                    |r| r.get(0),
                )
                .optional()
                .map_err(DbError::from)
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.conn
                .query_row(
                    "SELECT id FROM clips WHERE file_path = ?1 LIMIT 1",
                    params![file_path],
                    |r| r.get(0),
                )
                .optional()
                .map_err(DbError::from)
        }
    }

    pub fn insert_recovered_clip(
        &self,
        clip: &NewClip,
        recovered_from: Option<&Path>,
    ) -> Result<Option<ClipRecord>, DbError> {
        self.with_immediate_tx(|| {
            // A user could have emptied Trash during the probe.
            match self.can_recover(clip, None) {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(DbError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            }
            if let Some(source) = recovered_from {
                if !self.published_by_recovery(source, Path::new(&clip.file_path))? {
                    return Ok(None);
                }
            }
            let added = self.insert_capture_rows(clip, &[], &SaveOptions::default())?;
            if let (Some(_), Some(source)) = (&added, recovered_from) {
                self.exclude_recovery(source)?;
            }
            Ok(added)
        })
    }

    fn can_recover(&self, clip: &NewClip, expected: Option<&str>) -> Result<bool, DbError> {
        let path = Path::new(&clip.file_path);
        if self.recovery_excluded(path)? {
            return Ok(false);
        }
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() || meta.len() as i64 != clip.file_size_bytes {
            return Ok(false);
        }
        if let Some(stamp) = expected {
            if file_identity(&meta)? != stamp {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Inserts a batch of imported clips inside a single `BEGIN IMMEDIATE` transaction so bulk
    /// folder imports avoid sustained WAL write-lock contention with the headless daemon.
    pub fn insert_clips_batch(&self, clips: &[NewClip]) -> Result<usize, DbError> {
        if clips.is_empty() {
            return Ok(0);
        }
        self.with_immediate_tx(|| {
            let mut imported = 0usize;
            for clip in clips {
                if self.path_exists_in_db(&clip.file_path)? {
                    continue;
                }
                let id = Uuid::new_v4().to_string();
                let inserted = self.conn.execute(
                    "INSERT INTO clips (
                        id, file_path, drive_uuid, game_name, session_id, created_at,
                        duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                        cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?15, NULL, 0, NULL)
                    ON CONFLICT(file_path) DO NOTHING",
                    params![
                        id,
                        clip.file_path,
                        clip.drive_uuid,
                        clip.game_name,
                        clip.session_id,
                        clip.created_at,
                        clip.duration_ms.max(0),
                        clip.width.max(0),
                        clip.height.max(0),
                        sanitize_fps(clip.fps),
                        clip.codec,
                        i32::from(clip.is_hdr),
                        clip.file_size_bytes.max(0),
                        clip.tracks_json,
                        clip.health_json,
                    ],
                )?;
                if inserted > 0 {
                    imported += 1;
                }
            }
            Ok(imported)
        })
    }

    /// Inserts a clip or refreshes its metadata atomically (clearing stale edits, bookmarks,
    /// transcripts, and FTS entries) when a file at the same path is overwritten.
    pub fn upsert_clip_by_path(&self, clip: &NewClip) -> Result<ClipRecord, DbError> {
        self.with_immediate_tx(|| {
            let safe_fps = sanitize_fps(clip.fps);
            if let Some(existing_id) = self.find_clip_id_by_path(&clip.file_path)? {
                self.conn.execute(
                    "UPDATE clips
                     SET file_path = ?1,
                         drive_uuid = ?2,
                         game_name = ?3,
                         session_id = ?4,
                         created_at = ?5,
                         duration_ms = ?6,
                         width = ?7,
                         height = ?8,
                         fps = ?9,
                         codec = ?10,
                         is_hdr = ?11,
                         file_size_bytes = ?12,
                         cover_frame_ms = NULL,
                         tracks_json = ?13,
                         health_json = ?14,
                         watched_at = NULL,
                         is_favorite = 0,
                         deleted_at = NULL
                     WHERE id = ?15",
                    params![
                        clip.file_path,
                        clip.drive_uuid,
                        clip.game_name,
                        clip.session_id,
                        clip.created_at,
                        clip.duration_ms.max(0),
                        clip.width.max(0),
                        clip.height.max(0),
                        safe_fps,
                        clip.codec,
                        i32::from(clip.is_hdr),
                        clip.file_size_bytes.max(0),
                        clip.tracks_json,
                        clip.health_json,
                        existing_id,
                    ],
                )?;
                self.conn.execute(
                    "DELETE FROM clip_edits WHERE clip_id = ?1",
                    params![existing_id],
                )?;
                self.conn.execute(
                    "DELETE FROM transcripts WHERE clip_id = ?1",
                    params![existing_id],
                )?;
                self.conn.execute(
                    "DELETE FROM bookmarks WHERE clip_id = ?1",
                    params![existing_id],
                )?;
                self.conn.execute(
                    "DELETE FROM transcripts_fts WHERE clip_id = ?1",
                    params![existing_id],
                )?;
                self.get_clip(&existing_id)?
                    .ok_or_else(|| DbError::InvalidInput("Updated clip vanished".into()))
            } else {
                let id = Uuid::new_v4().to_string();
                self.conn.execute(
                    "INSERT INTO clips (
                        id, file_path, drive_uuid, game_name, session_id, created_at,
                        duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                        cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?15, NULL, 0, NULL)",
                    params![
                        id,
                        clip.file_path,
                        clip.drive_uuid,
                        clip.game_name,
                        clip.session_id,
                        clip.created_at,
                        clip.duration_ms.max(0),
                        clip.width.max(0),
                        clip.height.max(0),
                        safe_fps,
                        clip.codec,
                        i32::from(clip.is_hdr),
                        clip.file_size_bytes.max(0),
                        clip.tracks_json,
                        clip.health_json,
                    ],
                )?;
                self.get_clip(&id)?
                    .ok_or_else(|| DbError::InvalidInput("Inserted clip vanished".into()))
            }
        })
    }

    /// Atomically inserts a newly saved clip together with any pending live bookmarks in one
    /// `BEGIN IMMEDIATE` transaction so a crash or busy error never drops bookmarks.
    pub fn insert_clip_with_bookmarks(
        &self,
        clip: &NewClip,
        bookmarks: &[(i64, String, String, i64)],
    ) -> Result<Option<ClipRecord>, DbError> {
        self.with_immediate_tx(|| {
            self.insert_capture_rows(clip, bookmarks, &SaveOptions::default())
        })
    }

    pub fn insert_capture(
        &self,
        clip: &NewClip,
        bookmarks: &[(i64, String, String, i64)],
        options: &SaveOptions,
    ) -> Result<Option<ClipRecord>, DbError> {
        self.with_immediate_tx(|| {
            // A queued retry and a deletion must not cross in flight.
            if !self.can_recover(clip, options.file_identity.as_deref())? {
                return Err(DbError::CaptureConflict);
            }
            self.insert_capture_rows(clip, bookmarks, options)
        })
    }

    fn insert_capture_rows(
        &self,
        clip: &NewClip,
        bookmarks: &[(i64, String, String, i64)],
        options: &SaveOptions,
    ) -> Result<Option<ClipRecord>, DbError> {
        if let Some(id) = self.find_clip_id_by_path(&clip.file_path)? {
            // A retry only acknowledges its own active receipt. Reapplying
            // actions to another clip, especially undo, could lose footage.
            if !options.job_id.is_empty()
                && !self.get_clip(&id)?.is_some_and(|row| {
                    row.deleted_at.is_some() == options.undone_at.is_some()
                        && serde_json::from_str::<serde_json::Value>(&row.health_json)
                            .is_ok_and(|h| h["capture_id"] == options.job_id)
                })
            {
                return Err(DbError::CaptureConflict);
            }
            return Ok(None);
        }
        let clip_id = Uuid::new_v4().to_string();
        let inserted = self.conn.execute(
                "INSERT INTO clips (
                    id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?15, NULL, 0, ?16)
                ON CONFLICT(file_path) DO NOTHING",
                params![
                    clip_id,
                    clip.file_path,
                    clip.drive_uuid,
                    clip.game_name,
                    clip.session_id,
                    clip.created_at,
                    clip.duration_ms.max(0),
                    clip.width.max(0),
                    clip.height.max(0),
                    sanitize_fps(clip.fps),
                    clip.codec,
                    i32::from(clip.is_hdr),
                    clip.file_size_bytes.max(0),
                    clip.tracks_json,
                    clip.health_json,
                    options.undone_at,
                ],
            )?;
        if inserted == 0 {
            return Ok(None);
        }
        if options.favorite {
            self.conn
                .execute("UPDATE clips SET is_favorite=1 WHERE id=?1", [&clip_id])?;
        }
        if let Some(id) = &options.collection_id {
            self.conn.execute(
                "INSERT INTO collection_clips(collection_id,clip_id,added_at)
                    SELECT id,?2,?3 FROM collections WHERE id=?1",
                params![id, clip_id, clip.created_at],
            )?;
        }
        for (ts_ms, note, source, _created_at) in bookmarks {
            let safe_source = if source == "voice" { "voice" } else { "manual" };
            let bm_id = Uuid::new_v4().to_string();
            self.conn.execute(
                "INSERT INTO bookmarks (id, clip_id, timestamp_ms, note, source)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                params![bm_id, clip_id, (*ts_ms).max(0), note, safe_source],
            )?;
            if !note.trim().is_empty() {
                self.conn.execute(
                    "INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
                         VALUES (?1, 'bookmark', ?2, ?3)",
                    params![clip_id, bm_id, note],
                )?;
            }
        }
        self.get_clip(&clip_id)
    }

    pub fn get_clip(&self, clip_id: &str) -> Result<Option<ClipRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                        duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                        cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
                 FROM clips WHERE id = ?1",
                params![clip_id],
                map_clip_row,
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn rename_clip(&self, clip_id: &str, title: Option<&str>) -> Result<bool, DbError> {
        let cleaned = title
            .map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
            .map(|s| s.trim().chars().take(120).collect::<String>())
            .filter(|s| !s.is_empty());
        self.with_immediate_tx(|| {
            let updated = self.conn.execute(
                "UPDATE clips SET title = ?1 WHERE id = ?2",
                params![cleaned, clip_id],
            )?;
            if updated > 0 {
                self.conn.execute(
                    "DELETE FROM transcripts_fts WHERE clip_id = ?1 AND source_kind = 'title'",
                    params![clip_id],
                )?;
                if let Some(ref t) = cleaned {
                    self.conn.execute(
                        "INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
                         VALUES (?1, 'title', ?1, ?2)",
                        params![clip_id, t],
                    )?;
                }
            }
            Ok(updated > 0)
        })
    }

    /// One indexed lookup for desktop notifications. Break timestamp ties by
    /// insertion order (created_at has only second precision).
    pub fn newest_active_clip(&self) -> Result<Option<ClipRecord>, DbError> {
        Ok(self.conn.query_row(
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
             FROM clips WHERE deleted_at IS NULL AND created_at =
             (SELECT MAX(created_at) FROM clips WHERE deleted_at IS NULL)
             ORDER BY rowid DESC LIMIT 1",[],map_clip_row).optional()?)
    }

    pub fn list_clips(&self, include_deleted: bool) -> Result<Vec<ClipRecord>, DbError> {
        let sql = if include_deleted {
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
             FROM clips
             ORDER BY created_at DESC"
        } else {
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
             FROM clips
             WHERE deleted_at IS NULL
             ORDER BY created_at DESC"
        };

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], map_clip_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// Use a stable cursor, including when several saves have the same timestamp.
    /// A concurrent insert at the front must not duplicate or shift later pages.
    pub fn active_clip_page(
        &self,
        before: Option<(i64, &str)>,
        size: u32,
    ) -> Result<Vec<ClipRecord>, DbError> {
        let columns="SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
             FROM clips WHERE deleted_at IS NULL";
        let cursor = if before.is_some() {
            "AND (created_at,id)<(?2,?3)"
        } else {
            ""
        };
        let sql = format!("{columns} {cursor} ORDER BY created_at DESC,id DESC LIMIT ?1");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let size = size.clamp(1, 512);
        let rows = if let Some((at, id)) = before {
            stmt.query_map(params![size, at, id], map_clip_row)?
        } else {
            stmt.query_map([size], map_clip_row)?
        };
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Every clip's path, trashed ones included, folded the way path lookups compare them.
    pub fn all_clip_path_keys(&self) -> Result<std::collections::HashSet<String>, DbError> {
        let mut stmt = self.conn.prepare("SELECT file_path FROM clips")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = std::collections::HashSet::new();
        for item in rows {
            out.insert(clip_path_key(&item?));
        }
        Ok(out)
    }

    pub fn list_trashed_clips(&self) -> Result<Vec<ClipRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at, title
             FROM clips
             WHERE deleted_at IS NOT NULL
             ORDER BY deleted_at DESC",
        )?;
        let rows = stmt.query_map([], map_clip_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn mark_clip_watched(&self, clip_id: &str, watched_at: i64) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET watched_at = ?1 WHERE id = ?2",
            params![watched_at, clip_id],
        )?;
        Ok(updated > 0)
    }

    pub fn toggle_favorite(&self, clip_id: &str) -> Result<bool, DbError> {
        let fav: Option<i32> = self
            .conn
            .query_row(
                "UPDATE clips SET is_favorite = 1 - is_favorite WHERE id = ?1 AND deleted_at IS NULL RETURNING is_favorite",
                params![clip_id],
                |row| row.get(0),
            )
            .optional()?;
        fav.map(|v| v != 0)
            .ok_or_else(|| DbError::InvalidInput("Clip no longer available.".into()))
    }

    pub fn set_cover_frame(&self, clip_id: &str, cover_frame_ms: i64) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET cover_frame_ms = ?1 WHERE id = ?2",
            params![cover_frame_ms.max(0), clip_id],
        )?;
        Ok(updated > 0)
    }

    /// Atomically updates all probed clip metadata after a lossless trim replace, resets stale
    /// `clip_edits` / `cover_frame_ms` / `transcripts` / `transcripts_fts`, and remaps surviving
    /// bookmarks onto the trimmed timeline (deleting bookmarks that fell outside kept intervals).
    #[allow(clippy::too_many_arguments)]
    pub fn update_clip_after_replace(
        &self,
        clip_id: &str,
        duration_ms: i64,
        width: i32,
        height: i32,
        fps: f64,
        codec: &str,
        is_hdr: bool,
        file_size_bytes: i64,
        tracks_json: &str,
        trim_context: Option<(&ClipEditPayload, i64)>,
    ) -> Result<bool, DbError> {
        self.with_immediate_tx(|| {
            let safe_dur = duration_ms.max(0);
            let updated = self.conn.execute(
                "UPDATE clips
                 SET duration_ms = ?1,
                     width = ?2,
                     height = ?3,
                     fps = ?4,
                     codec = ?5,
                     is_hdr = ?6,
                     file_size_bytes = ?7,
                     tracks_json = ?8,
                     cover_frame_ms = NULL
                 WHERE id = ?9",
                params![
                    safe_dur,
                    width.max(0),
                    height.max(0),
                    sanitize_fps(fps),
                    codec,
                    i32::from(is_hdr),
                    file_size_bytes.max(0),
                    tracks_json,
                    clip_id,
                ],
            )?;
            self.conn.execute(
                "DELETE FROM clip_edits WHERE clip_id = ?1",
                params![clip_id],
            )?;
            let existing_transcript_json: Option<String> = self
                .conn
                .query_row(
                    "SELECT segments_json FROM transcripts WHERE clip_id = ?1",
                    params![clip_id],
                    |r| r.get(0),
                )
                .optional()?;
            self.conn.execute(
                "DELETE FROM transcripts WHERE clip_id = ?1",
                params![clip_id],
            )?;
            self.conn.execute(
                "DELETE FROM transcripts_fts WHERE clip_id = ?1 AND source_kind = 'transcript'",
                params![clip_id],
            )?;
            if let Some((edit, orig_dur_ms)) = trim_context {
                let timeline = EditTimeline::new(edit, orig_dur_ms)
                    .map_err(|e| DbError::InvalidInput(e.into()))?;
                let kept_abs: Vec<_> = timeline.kept.iter()
                    .map(|(a,b)| (a+timeline.start,b+timeline.start)).collect();
                if let Some(raw_json) = existing_transcript_json {
                    if let Ok(segs) = serde_json::from_str::<Vec<CaptionSegment>>(&raw_json) {
                        let remapped_caps = remap_captions(&segs,timeline.start,&timeline.kept,safe_dur);
                        if !remapped_caps.is_empty() {
                            if let Ok(new_json) = serde_json::to_string(&remapped_caps) {
                                let full_text = remapped_caps
                                    .iter()
                                    .map(|c| c.text.trim())
                                    .filter(|t| !t.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map_or(0, |d| d.as_secs() as i64);
                                self.conn.execute(
                                    "INSERT INTO transcripts (clip_id, segments_json, full_text, updated_at)
                                     VALUES (?1, ?2, ?3, ?4)",
                                    params![clip_id, new_json, full_text, now],
                                )?;
                                if !full_text.is_empty() {
                                    self.conn.execute(
                                        "INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
                                         VALUES (?1, 'transcript', ?1, ?2)",
                                        params![clip_id, full_text],
                                    )?;
                                }
                            }
                        }
                    }
                }
                let existing_bms: Vec<(String, i64)> = {
                    let mut stmt = self
                        .conn
                        .prepare("SELECT id, timestamp_ms FROM bookmarks WHERE clip_id = ?1")?;
                    let rows = stmt
                        .query_map(params![clip_id], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows
                };
                for (bm_id, ts) in existing_bms {
                    let mut prior_kept = 0i64;
                    let mut remapped: Option<i64> = None;
                    for &(s, e) in &kept_abs {
                        if ts >= s && ts < e {
                            let shifted = prior_kept.saturating_add(ts.saturating_sub(s));
                            remapped = Some(shifted.clamp(0, safe_dur));
                            break;
                        }
                        prior_kept = prior_kept.saturating_add(e.saturating_sub(s).max(0));
                    }
                    if let Some(new_ts) = remapped {
                        self.conn.execute(
                            "UPDATE bookmarks SET timestamp_ms = ?1 WHERE id = ?2",
                            params![new_ts, bm_id],
                        )?;
                    } else {
                        self.conn.execute(
                            "DELETE FROM transcripts_fts WHERE source_kind = 'bookmark' AND source_id = ?1",
                            params![bm_id],
                        )?;
                        self.conn.execute(
                            "DELETE FROM bookmarks WHERE id = ?1",
                            params![bm_id],
                        )?;
                    }
                }
            } else {
                self.conn.execute(
                    "DELETE FROM transcripts_fts
                     WHERE source_kind = 'bookmark'
                       AND source_id IN (SELECT id FROM bookmarks WHERE clip_id = ?1 AND timestamp_ms > ?2)",
                    params![clip_id, safe_dur],
                )?;
                self.conn.execute(
                    "DELETE FROM bookmarks WHERE clip_id = ?1 AND timestamp_ms > ?2",
                    params![clip_id, safe_dur],
                )?;
            }
            Ok(updated > 0)
        })
    }

    pub fn update_clip_path(
        &self,
        clip_id: &str,
        new_path: &str,
        drive_uuid: Option<&str>,
    ) -> Result<bool, DbError> {
        self.with_immediate_tx(|| {
            #[cfg(target_os = "windows")]
            let collision: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM clips
                     WHERE id != ?1
                       AND LOWER(REPLACE(file_path, '/', '\\')) = LOWER(REPLACE(?2, '/', '\\'))
                     LIMIT 1",
                    params![clip_id, new_path],
                    |r| r.get(0),
                )
                .optional()?;
            #[cfg(not(target_os = "windows"))]
            let collision: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM clips WHERE id != ?1 AND file_path = ?2 LIMIT 1",
                    params![clip_id, new_path],
                    |r| r.get(0),
                )
                .optional()?;
            if collision.is_some() {
                return Err(DbError::InvalidInput(format!(
                    "Another clip already uses that file: {new_path}"
                )));
            }
            let updated = if let Some(uuid) = drive_uuid {
                self.conn.execute(
                    "UPDATE clips SET file_path = ?1, drive_uuid = ?2 WHERE id = ?3",
                    params![new_path, uuid, clip_id],
                )?
            } else {
                self.conn.execute(
                    "UPDATE clips SET file_path = ?1 WHERE id = ?2",
                    params![new_path, clip_id],
                )?
            };
            Ok(updated > 0)
        })
    }

    /// Re-links clips whose drive mount prefix changed (e.g., Windows E:\ -> F:\) using matching Volume UUID.
    /// Enforces path-segment boundaries, normalizes separators, and skips colliding targets cleanly.
    pub fn relink_drive_prefix(
        &self,
        drive_uuid: &str,
        old_prefix: &str,
        new_prefix: &str,
    ) -> Result<usize, DbError> {
        let is_win_style =
            cfg!(target_os = "windows") || old_prefix.contains('\\') || new_prefix.contains('\\');
        let sep = if is_win_style { '\\' } else { '/' };
        let norm_old = if is_win_style {
            old_prefix.trim().replace('/', "\\")
        } else {
            old_prefix.trim().to_string()
        };
        let norm_new = if is_win_style {
            new_prefix.trim().replace('/', "\\")
        } else {
            new_prefix.trim().to_string()
        };
        let old_base = norm_old.trim_end_matches(['\\', '/']);
        let new_base = norm_new.trim_end_matches(['\\', '/']);
        if old_base.is_empty() || new_base.is_empty() {
            return Err(DbError::InvalidInput(
                "Both old and new drive prefixes must be non-empty.".into(),
            ));
        }

        self.with_immediate_tx(|| {
            let mut stmt = self
                .conn
                .prepare("SELECT id, file_path FROM clips WHERE drive_uuid = ?1")?;
            let rows: Vec<(String, String)> = stmt
                .query_map(params![drive_uuid], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            drop(stmt);

            let old_base_lower = old_base.to_ascii_lowercase();
            let mut count = 0usize;
            for (id, raw_path) in rows {
                let norm_path = if is_win_style {
                    raw_path.replace('/', "\\")
                } else {
                    raw_path.clone()
                };
                let rest = if is_win_style {
                    let lower = norm_path.to_ascii_lowercase();
                    if lower.starts_with(&old_base_lower) {
                        let tail = &norm_path[old_base.len()..];
                        if tail.is_empty() || tail.starts_with('\\') || tail.starts_with('/') {
                            Some(tail)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    norm_path
                        .strip_prefix(old_base)
                        .filter(|tail| tail.is_empty() || tail.starts_with('/'))
                };
                if let Some(tail) = rest {
                    let updated_path = if tail.is_empty() {
                        format!("{new_base}{sep}")
                    } else {
                        format!("{new_base}{tail}")
                    };
                    if updated_path == raw_path {
                        continue;
                    }
                    // Skip colliding paths rather than rolling back all other valid relinks
                    // (case/separator-insensitive on Windows-style paths).
                    let collision: Option<String> = if is_win_style {
                        self.conn
                            .query_row(
                                "SELECT id FROM clips WHERE LOWER(REPLACE(file_path, '/', '\\')) = LOWER(REPLACE(?1, '/', '\\')) AND id != ?2 LIMIT 1",
                                params![updated_path, id],
                                |r| r.get(0),
                            )
                            .optional()?
                    } else {
                        self.conn
                            .query_row(
                                "SELECT id FROM clips WHERE file_path = ?1 AND id != ?2 LIMIT 1",
                                params![updated_path, id],
                                |r| r.get(0),
                            )
                            .optional()?
                    };
                    if collision.is_some() {
                        continue;
                    }
                    self.conn.execute(
                        "UPDATE clips SET file_path = ?1 WHERE id = ?2",
                        params![updated_path, id],
                    )?;
                    count += 1;
                }
            }
            Ok(count)
        })
    }

    pub fn soft_delete_clip(&self, clip_id: &str, deleted_at: i64) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![deleted_at, clip_id],
        )?;
        Ok(updated > 0)
    }

    pub fn trash_clips(&self, ids: &[String], at: i64) -> Result<Vec<String>, DbError> {
        self.with_immediate_tx(|| {
            let mut changed = Vec::new();
            let mut statement = self.conn.prepare_cached(
                "UPDATE clips SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            )?;
            for id in ids {
                if statement.execute(params![at, id])? == 1 {
                    changed.push(id.clone());
                }
            }
            Ok(changed)
        })
    }

    pub fn restore_clip(&self, clip_id: &str) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL",
            params![clip_id],
        )?;
        Ok(updated > 0)
    }

    /// Keep the trashed row (and its FTS/edits) as the retry record until
    /// cleanup succeeds. Hold the write transaction across the local unlink so
    /// a competing restore or import cannot acquire this path in between.
    pub fn permanently_delete_trashed_clip(
        &self,
        clip_id: &str,
        cleanup: impl FnOnce(&ClipRecord, bool) -> Result<(), String>,
    ) -> Result<bool, DbError> {
        self.with_immediate_tx(|| {
            let Some(clip) = self.get_clip(clip_id)? else {
                return Ok(false);
            };
            if clip.deleted_at.is_none() {
                return Ok(false);
            }
            let deleted = self.conn.execute(
                "DELETE FROM clips WHERE id = ?1 AND deleted_at IS NOT NULL",
                params![clip_id],
            )?;
            if deleted == 0 {
                return Ok(false);
            }
            self.conn.execute(
                "DELETE FROM transcripts_fts WHERE clip_id = ?1",
                params![clip_id],
            )?;
            if !self.path_exists_in_db(&clip.file_path)? {
                // A recovered/imported copy may name the same companion even
                // when its gameplay path differs. Never remove its footage.
                let keep_camera = if let Some(track) =
                    crate::facecam::FacecamTrack::from_health(&clip.health_json)
                {
                    let path = track
                        .path(Path::new(&clip.file_path))
                        .ok_or_else(|| DbError::InvalidInput("Invalid facecam folder.".into()))?;
                    self.path_exists_in_db(&path.to_string_lossy())? || self.conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM clips WHERE instr(lower(health_json),?1)>0)",
                        [track.id.to_string()], |row| row.get::<_,bool>(0))?
                } else {
                    false
                };
                self.exclude_legacy_backup(&clip)?;
                let original = Path::new(&clip.file_path);
                let available = original.is_file();
                cleanup(&clip, keep_camera).map_err(DbError::InvalidInput)?;
                if !available || original.exists() {
                    self.exclude_original(&clip)?;
                }
            }
            Ok(true)
        })
    }

    pub fn permanently_delete_clip(&self, clip_id: &str) -> Result<bool, DbError> {
        self.with_immediate_tx(|| {
            if let Some(clip) = self.get_clip(clip_id)? {
                self.exclude_legacy_backup(&clip)?;
                self.exclude_original(&clip)?;
            }
            let deleted = self
                .conn
                .execute("DELETE FROM clips WHERE id = ?1", params![clip_id])?;
            self.conn.execute(
                "DELETE FROM transcripts_fts WHERE clip_id = ?1",
                params![clip_id],
            )?;
            Ok(deleted > 0)
        })
    }

    pub fn get_clip_edit(&self, clip_id: &str) -> Result<Option<ClipEditRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT clip_id, trim_start_ms, trim_end_ms, middle_cuts_json,
                        track_settings_json, crop_json, updated_at
                 FROM clip_edits WHERE clip_id = ?1",
                params![clip_id],
                |row| {
                    Ok(ClipEditRecord {
                        clip_id: row.get(0)?,
                        trim_start_ms: row.get(1)?,
                        trim_end_ms: row.get(2)?,
                        middle_cuts_json: row.get(3)?,
                        track_settings_json: row.get(4)?,
                        crop_json: row.get(5)?,
                        updated_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn upsert_clip_edit(&self, edit: &ClipEditRecord) -> Result<(), DbError> {
        let start = edit.trim_start_ms.max(0);
        if let Some(end) = edit.trim_end_ms {
            if end <= start {
                return Err(DbError::InvalidInput(
                    "The end must come after the start.".into(),
                ));
            }
        }
        self.conn.execute(
            "INSERT INTO clip_edits (
                clip_id, trim_start_ms, trim_end_ms, middle_cuts_json,
                track_settings_json, crop_json, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(clip_id) DO UPDATE SET
                trim_start_ms = excluded.trim_start_ms,
                trim_end_ms = excluded.trim_end_ms,
                middle_cuts_json = excluded.middle_cuts_json,
                track_settings_json = excluded.track_settings_json,
                crop_json = excluded.crop_json,
                updated_at = excluded.updated_at",
            params![
                edit.clip_id,
                start,
                edit.trim_end_ms,
                edit.middle_cuts_json,
                edit.track_settings_json,
                edit.crop_json,
                edit.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn add_bookmark(
        &self,
        clip_id: &str,
        timestamp_ms: i64,
        note: &str,
        source: &str,
    ) -> Result<BookmarkRecord, DbError> {
        let id = Uuid::new_v4().to_string();
        let ts = timestamp_ms.max(0);
        self.with_immediate_tx(|| {
            self.conn.execute(
                "INSERT INTO bookmarks (id, clip_id, timestamp_ms, note, source)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, clip_id, ts, note, source],
            )?;
            if !note.trim().is_empty() {
                self.conn.execute(
                    "INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
                     VALUES (?1, 'bookmark', ?2, ?3)",
                    params![clip_id, id, note],
                )?;
            }
            Ok(BookmarkRecord {
                id,
                clip_id: clip_id.to_string(),
                timestamp_ms: ts,
                note: note.to_string(),
                source: source.to_string(),
            })
        })
    }

    pub fn list_bookmarks(&self, clip_id: &str) -> Result<Vec<BookmarkRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, clip_id, timestamp_ms, note, source
             FROM bookmarks
             WHERE clip_id = ?1
             ORDER BY timestamp_ms ASC",
        )?;
        let rows = stmt.query_map(params![clip_id], |row| {
            Ok(BookmarkRecord {
                id: row.get(0)?,
                clip_id: row.get(1)?,
                timestamp_ms: row.get(2)?,
                note: row.get(3)?,
                source: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn delete_bookmark(&self, bookmark_id: &str) -> Result<bool, DbError> {
        self.with_immediate_tx(|| {
            let deleted = self
                .conn
                .execute("DELETE FROM bookmarks WHERE id = ?1", params![bookmark_id])?;
            self.conn.execute(
                "DELETE FROM transcripts_fts WHERE source_kind = 'bookmark' AND source_id = ?1",
                params![bookmark_id],
            )?;
            Ok(deleted > 0)
        })
    }

    pub fn has_captions(&self, clip_id: &str) -> Result<bool, DbError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM transcripts WHERE clip_id=?1 AND full_text <> '')",
            [clip_id],
            |row| row.get(0),
        )?)
    }

    pub fn get_transcript(&self, clip_id: &str) -> Result<Option<TranscriptRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT clip_id, segments_json, full_text, updated_at
                 FROM transcripts WHERE clip_id = ?1",
                params![clip_id],
                |row| {
                    Ok(TranscriptRecord {
                        clip_id: row.get(0)?,
                        segments_json: row.get(1)?,
                        full_text: row.get(2)?,
                        updated_at: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(DbError::from)
    }

    pub fn save_edit_snapshot(
        &self,
        clip_id: &str,
        expected_path: &str,
        edit: Option<&ClipEditRecord>,
        transcript: Option<&TranscriptRecord>,
    ) -> Result<(), DbError> {
        self.with_immediate_tx(|| {
            if !self
                .get_clip(clip_id)?
                .is_some_and(|clip| clip.deleted_at.is_none() && clip.file_path == expected_path)
                || edit.is_some_and(|e| e.clip_id != clip_id)
                || transcript.is_some_and(|t| t.clip_id != clip_id)
            {
                return Err(DbError::InvalidInput(
                    "Clip changed. Reopen it before saving.".into(),
                ));
            }
            if let Some(edit) = edit {
                self.upsert_clip_edit(edit)?;
            }
            if let Some(tr) = transcript {
                self.write_transcript(tr)?;
            }
            Ok(())
        })
    }

    pub fn upsert_transcript(&self, record: &TranscriptRecord) -> Result<(), DbError> {
        self.with_immediate_tx(|| self.write_transcript(record))
    }

    fn write_transcript(&self, record: &TranscriptRecord) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO transcripts (clip_id, segments_json, full_text, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(clip_id) DO UPDATE SET
                    segments_json = excluded.segments_json,
                    full_text = excluded.full_text,
                    updated_at = excluded.updated_at",
            params![
                record.clip_id,
                record.segments_json,
                record.full_text,
                record.updated_at,
            ],
        )?;
        self.conn.execute(
            "DELETE FROM transcripts_fts WHERE clip_id = ?1 AND source_kind = 'transcript'",
            params![record.clip_id],
        )?;
        if !record.full_text.trim().is_empty() {
            self.conn.execute(
                "INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
                     VALUES (?1, 'transcript', ?1, ?2)",
                params![record.clip_id, record.full_text],
            )?;
        }
        Ok(())
    }

    /// Searches indexed transcripts & bookmark notes safely (never crashes on FTS5 punctuation
    /// and excludes soft-deleted clips).
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<LibrarySearchHit>, DbError> {
        let Some(safe_query) = sanitize_fts5_query(query) else {
            return Ok(Vec::new());
        };
        let clamped_limit = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT f.clip_id, f.source_kind, snippet(transcripts_fts, 3, '[', ']', '...', 12)
             FROM transcripts_fts f
             INNER JOIN clips c ON c.id = f.clip_id
             WHERE transcripts_fts MATCH ?1 AND c.deleted_at IS NULL
             ORDER BY bm25(transcripts_fts)
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![safe_query, clamped_limit], |row| {
            Ok(LibrarySearchHit {
                clip_id: row.get(0)?,
                source_kind: row.get(1)?,
                snippet: row.get(2)?,
            })
        })?;
        let mut hits = Vec::new();
        for hit in rows {
            hits.push(hit?);
        }
        Ok(hits)
    }

    fn clean_collection_name(name: &str) -> Result<String, DbError> {
        let clean = name.trim();
        if clean.is_empty() {
            return Err(DbError::InvalidInput("Give the collection a name.".into()));
        }
        if clean.chars().count() > 80 || clean.chars().any(char::is_control) {
            return Err(DbError::InvalidInput(
                "Collection names can be up to 80 characters.".into(),
            ));
        }
        Ok(clean.to_string())
    }

    fn collection_name_taken(&self, name: &str, except_id: Option<&str>) -> Result<bool, DbError> {
        let taken: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM collections WHERE name = ?1 COLLATE NOCASE AND id != ?2",
            params![name, except_id.unwrap_or("")],
            |r| r.get(0),
        )?;
        Ok(taken > 0)
    }

    pub fn create_collection(&self, name: &str, now_ts: i64) -> Result<CollectionRecord, DbError> {
        let clean = Self::clean_collection_name(name)?;
        if self.collection_name_taken(&clean, None)? {
            return Err(DbError::InvalidInput(format!(
                "There's already a collection called \"{clean}\"."
            )));
        }
        let id = Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO collections (id, name, created_at) VALUES (?1, ?2, ?3)",
            params![id, clean, now_ts],
        )?;
        Ok(CollectionRecord {
            id,
            name: clean,
            created_at: now_ts,
            clip_count: 0,
        })
    }

    pub fn rename_collection(&self, collection_id: &str, name: &str) -> Result<(), DbError> {
        let clean = Self::clean_collection_name(name)?;
        if self.collection_name_taken(&clean, Some(collection_id))? {
            return Err(DbError::InvalidInput(format!(
                "There's already a collection called \"{clean}\"."
            )));
        }
        self.conn.execute(
            "UPDATE collections SET name = ?2 WHERE id = ?1",
            params![collection_id, clean],
        )?;
        Ok(())
    }

    /// Removes the collection only; its clips stay in the library.
    pub fn delete_collection(&self, collection_id: &str) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM collections WHERE id = ?1",
            params![collection_id],
        )?;
        Ok(())
    }

    pub fn list_collections(&self) -> Result<Vec<CollectionRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT col.id, col.name, col.created_at,
                    (SELECT COUNT(*) FROM collection_clips cc
                     INNER JOIN clips c ON c.id = cc.clip_id
                     WHERE cc.collection_id = col.id AND c.deleted_at IS NULL)
             FROM collections col
             ORDER BY col.name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CollectionRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
                clip_count: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn add_clip_to_collection(
        &self,
        collection_id: &str,
        clip_id: &str,
        now_ts: i64,
    ) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO collection_clips (collection_id, clip_id, added_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(collection_id, clip_id) DO NOTHING",
            params![collection_id, clip_id, now_ts],
        )?;
        Ok(())
    }

    pub fn remove_clip_from_collection(
        &self,
        collection_id: &str,
        clip_id: &str,
    ) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM collection_clips WHERE collection_id = ?1 AND clip_id = ?2",
            params![collection_id, clip_id],
        )?;
        Ok(())
    }

    pub fn list_collection_clip_ids(&self, collection_id: &str) -> Result<Vec<String>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT cc.clip_id
             FROM collection_clips cc
             INNER JOIN clips c ON c.id = cc.clip_id
             WHERE cc.collection_id = ?1 AND c.deleted_at IS NULL
             ORDER BY cc.added_at DESC",
        )?;
        let rows = stmt.query_map(params![collection_id], |r| r.get(0))?;
        let mut out = Vec::new();
        for id in rows {
            out.push(id?);
        }
        Ok(out)
    }

    pub fn list_clip_collection_ids(&self, clip_id: &str) -> Result<Vec<String>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT cc.collection_id
             FROM collection_clips cc
             INNER JOIN collections col ON col.id = cc.collection_id
             WHERE cc.clip_id = ?1
             ORDER BY col.name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map(params![clip_id], |r| r.get(0))?;
        let mut out = Vec::new();
        for id in rows {
            out.push(id?);
        }
        Ok(out)
    }

    pub fn upsert_tag(&self, name: &str, tag_type: &str) -> Result<TagRecord, DbError> {
        let clean = name.trim();
        if clean.is_empty() {
            return Err(DbError::InvalidInput("Give the tag a name.".into()));
        }
        let id = Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO tags (id, name, type) VALUES (?1, ?2, ?3)
             ON CONFLICT(name, type) DO NOTHING",
            params![id, clean, tag_type],
        )?;
        let resolved_id: String = self.conn.query_row(
            "SELECT id FROM tags WHERE name = ?1 AND type = ?2",
            params![clean, tag_type],
            |r| r.get(0),
        )?;
        Ok(TagRecord {
            id: resolved_id,
            name: clean.to_string(),
            tag_type: tag_type.to_string(),
        })
    }

    pub fn list_tags(&self) -> Result<Vec<TagRecord>, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, type FROM tags ORDER BY type ASC, name ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                tag_type: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn tag_clip(&self, clip_id: &str, tag_id: &str) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO clip_tags (clip_id, tag_id) VALUES (?1, ?2)
             ON CONFLICT(clip_id, tag_id) DO NOTHING",
            params![clip_id, tag_id],
        )?;
        Ok(())
    }

    pub fn untag_clip(&self, clip_id: &str, tag_id: &str) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM clip_tags WHERE clip_id = ?1 AND tag_id = ?2",
            params![clip_id, tag_id],
        )?;
        Ok(())
    }

    pub fn list_clip_tags(&self, clip_id: &str) -> Result<Vec<TagRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT t.id, t.name, t.type
             FROM tags t
             INNER JOIN clip_tags ct ON ct.tag_id = t.id
             WHERE ct.clip_id = ?1
             ORDER BY t.type ASC, t.name ASC",
        )?;
        let rows = stmt.query_map(params![clip_id], |row| {
            Ok(TagRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                tag_type: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn upsert_game_profile(&self, profile: &GameProfileRecord) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO game_profiles (
                exe_or_bundle_id, display_name, capture_mode, bitrate_cqp, fps,
                downscale_res, buffer_mode, audio_rules_json, blacklisted
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(exe_or_bundle_id) DO UPDATE SET
                display_name = excluded.display_name,
                capture_mode = excluded.capture_mode,
                bitrate_cqp = excluded.bitrate_cqp,
                fps = excluded.fps,
                downscale_res = excluded.downscale_res,
                buffer_mode = excluded.buffer_mode,
                audio_rules_json = excluded.audio_rules_json,
                blacklisted = excluded.blacklisted",
            params![
                profile.exe_or_bundle_id,
                profile.display_name,
                profile.capture_mode,
                profile.bitrate_cqp,
                profile.fps,
                profile.downscale_res,
                profile.buffer_mode,
                profile.audio_rules_json,
                i32::from(profile.blacklisted),
            ],
        )?;
        Ok(())
    }

    pub fn list_game_profiles(&self) -> Result<Vec<GameProfileRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT exe_or_bundle_id, display_name, capture_mode, bitrate_cqp, fps,
                    downscale_res, buffer_mode, audio_rules_json, blacklisted
             FROM game_profiles
             ORDER BY display_name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(GameProfileRecord {
                exe_or_bundle_id: row.get(0)?,
                display_name: row.get(1)?,
                capture_mode: row.get(2)?,
                bitrate_cqp: row.get(3)?,
                fps: row.get(4)?,
                downscale_res: row.get(5)?,
                buffer_mode: row.get(6)?,
                audio_rules_json: row.get(7)?,
                blacklisted: row.get::<_, i32>(8)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn storage_breakdown(&self) -> Result<Vec<StorageBreakdownEntry>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT game_name, COUNT(*) AS cnt, COALESCE(SUM(file_size_bytes +
                 CASE WHEN instr(health_json, '\"facecam\"') > 0 AND json_valid(health_json)
                 THEN CASE WHEN json_type(health_json, '$.facecam.bytes') = 'integer'
                           THEN max(0, json_extract(health_json, '$.facecam.bytes')) ELSE 0 END
                 ELSE 0 END), 0) AS total_bytes
             FROM clips
             WHERE deleted_at IS NULL
             GROUP BY game_name
             ORDER BY total_bytes DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(StorageBreakdownEntry {
                game_name: row.get(0)?,
                clip_count: row.get(1)?,
                total_bytes: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn list_cleanup_candidates(&self, older_than_ts: i64) -> Result<Vec<ClipRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.file_path, c.drive_uuid, c.game_name, c.session_id, c.created_at,
                    c.duration_ms, c.width, c.height, c.fps, c.codec, c.is_hdr, c.file_size_bytes,
                    c.cover_frame_ms, c.tracks_json, c.health_json, c.watched_at, c.is_favorite, c.deleted_at, c.title
             FROM clips c
             LEFT JOIN clip_edits e ON e.clip_id = c.id
             WHERE c.deleted_at IS NULL
               AND c.watched_at IS NULL
               AND c.is_favorite = 0
               AND e.clip_id IS NULL
               AND c.created_at <= ?1
             ORDER BY c.file_size_bytes DESC",
        )?;
        let rows = stmt.query_map(params![older_than_ts], map_clip_row)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn enqueue_export_job(
        &self,
        clip_id: &str,
        preset: &str,
        output_path: &str,
        now_ts: i64,
    ) -> Result<ExportJobRecord, DbError> {
        let id = Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO export_jobs (
                id, clip_id, preset, output_path, status, progress_pct,
                error_message, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, 'queued', 0.0, NULL, ?5, ?5)",
            params![id, clip_id, preset, output_path, now_ts],
        )?;
        // Keep the export list short: every finished job past the newest few hundred is dropped,
        // so months of exports don't slow every library refresh.
        self.conn.execute(
            "DELETE FROM export_jobs
             WHERE status NOT IN ('queued', 'running')
               AND id NOT IN (
                   SELECT id FROM export_jobs ORDER BY created_at DESC LIMIT ?1
               )",
            params![MAX_EXPORT_JOB_HISTORY],
        )?;
        Ok(ExportJobRecord {
            id,
            clip_id: clip_id.to_string(),
            preset: preset.to_string(),
            output_path: output_path.to_string(),
            status: "queued".to_string(),
            progress_pct: 0.0,
            error_message: None,
            created_at: now_ts,
            updated_at: now_ts,
        })
    }

    pub fn update_export_job_status(
        &self,
        job_id: &str,
        status: &str,
        progress_pct: f64,
        error_message: Option<&str>,
        updated_at: i64,
    ) -> Result<bool, DbError> {
        let pct = if progress_pct.is_finite() {
            progress_pct.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let updated = self.conn.execute(
            "UPDATE export_jobs
             SET status = ?1, progress_pct = ?2, error_message = ?3, updated_at = ?4
             WHERE id = ?5",
            params![status, pct, error_message, updated_at, job_id],
        )?;
        Ok(updated > 0)
    }

    pub fn list_export_jobs(&self) -> Result<Vec<ExportJobRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, clip_id, preset, output_path, status, progress_pct,
                    error_message, created_at, updated_at
             FROM export_jobs
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ExportJobRecord {
                id: row.get(0)?,
                clip_id: row.get(1)?,
                preset: row.get(2)?,
                output_path: row.get(3)?,
                status: row.get(4)?,
                progress_pct: row.get(5)?,
                error_message: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }
}

/// How two clip paths are compared: ignoring case and slash direction on Windows, exactly
/// elsewhere. Matches the SQL used by the path lookups.
pub fn clip_path_key(path: &str) -> String {
    if cfg!(target_os = "windows") {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_string()
    }
}

const MIGRATION_V6: &str = r#"
CREATE TABLE IF NOT EXISTS recovery_exclusions (
    path_key TEXT PRIMARY KEY,
    file_identity TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS recovery_publications (
    source_key TEXT PRIMARY KEY,
    source_identity TEXT NOT NULL,
    output_identity TEXT NOT NULL
);
"#;

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS clips (
    id TEXT PRIMARY KEY,
    file_path TEXT NOT NULL UNIQUE,
    drive_uuid TEXT,
    game_name TEXT NOT NULL,
    session_id TEXT,
    created_at INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0,
    height INTEGER NOT NULL DEFAULT 0,
    fps REAL NOT NULL DEFAULT 0.0,
    codec TEXT NOT NULL DEFAULT 'h264',
    is_hdr INTEGER NOT NULL DEFAULT 0,
    file_size_bytes INTEGER NOT NULL DEFAULT 0,
    cover_frame_ms INTEGER,
    tracks_json TEXT NOT NULL DEFAULT '[]',
    health_json TEXT NOT NULL DEFAULT '{}',
    watched_at INTEGER,
    is_favorite INTEGER NOT NULL DEFAULT 0,
    deleted_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_clips_game_created ON clips (game_name, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_clips_deleted ON clips (deleted_at);
CREATE INDEX IF NOT EXISTS idx_clips_session ON clips (session_id);

CREATE TABLE IF NOT EXISTS clip_edits (
    clip_id TEXT PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    trim_start_ms INTEGER NOT NULL DEFAULT 0,
    trim_end_ms INTEGER,
    middle_cuts_json TEXT NOT NULL DEFAULT '[]',
    track_settings_json TEXT NOT NULL DEFAULT '{}',
    crop_json TEXT NOT NULL DEFAULT '{}',
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bookmarks (
    id TEXT PRIMARY KEY,
    clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    timestamp_ms INTEGER NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL CHECK (source IN ('manual', 'voice'))
);

CREATE INDEX IF NOT EXISTS idx_bookmarks_clip ON bookmarks (clip_id, timestamp_ms);

CREATE TABLE IF NOT EXISTS transcripts (
    clip_id TEXT PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    segments_json TEXT NOT NULL DEFAULT '[]',
    full_text TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS transcripts_fts USING fts5(
    clip_id UNINDEXED,
    source_kind UNINDEXED,
    body
);

CREATE TABLE IF NOT EXISTS collections (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS collection_clips (
    collection_id TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    added_at INTEGER NOT NULL,
    PRIMARY KEY (collection_id, clip_id)
);

CREATE TABLE IF NOT EXISTS tags (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    type TEXT NOT NULL CHECK (type IN ('general', 'squad')),
    UNIQUE (name, type)
);

CREATE TABLE IF NOT EXISTS clip_tags (
    clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    tag_id TEXT NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (clip_id, tag_id)
);

CREATE TABLE IF NOT EXISTS game_profiles (
    exe_or_bundle_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    capture_mode TEXT NOT NULL DEFAULT 'active_game',
    bitrate_cqp INTEGER NOT NULL DEFAULT 22,
    fps INTEGER NOT NULL DEFAULT 60,
    downscale_res TEXT,
    buffer_mode TEXT NOT NULL DEFAULT 'ram_only',
    audio_rules_json TEXT NOT NULL DEFAULT '{}',
    blacklisted INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS export_jobs (
    id TEXT PRIMARY KEY,
    clip_id TEXT NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    preset TEXT NOT NULL,
    output_path TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'paused', 'completed', 'failed', 'cancelled')),
    progress_pct REAL NOT NULL DEFAULT 0.0,
    error_message TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_export_jobs_status ON export_jobs (status, created_at);
"#;

const MIGRATION_V2: &str = r#"
DROP TABLE IF EXISTS transcripts_fts;

CREATE VIRTUAL TABLE transcripts_fts USING fts5(
    clip_id UNINDEXED,
    source_kind UNINDEXED,
    source_id UNINDEXED,
    body
);

INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
SELECT clip_id, 'transcript', clip_id, full_text FROM transcripts WHERE trim(full_text) != '';

INSERT INTO transcripts_fts (clip_id, source_kind, source_id, body)
SELECT clip_id, 'bookmark', id, note FROM bookmarks WHERE trim(note) != '';

CREATE INDEX IF NOT EXISTS idx_clips_drive_uuid ON clips (drive_uuid);
CREATE INDEX IF NOT EXISTS idx_clips_active_created ON clips (created_at DESC) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_clips_trashed ON clips (deleted_at DESC) WHERE deleted_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_collection_clips_clip ON collection_clips (clip_id);
CREATE INDEX IF NOT EXISTS idx_clip_tags_tag ON clip_tags (tag_id);
CREATE INDEX IF NOT EXISTS idx_export_jobs_clip ON export_jobs (clip_id);
"#;

// Windows looks clips up by path ignoring case and slash direction. Without this index every
// save and every imported file scanned the whole library, which got slow with thousands of clips.
const MIGRATION_V3: &str = r#"
CREATE INDEX IF NOT EXISTS idx_clips_path_folded ON clips (LOWER(REPLACE(file_path, '/', '\')));
"#;

const MIGRATION_V4: &str = r#"
ALTER TABLE clips ADD COLUMN title TEXT;
"#;

const MIGRATION_V5: &str = r#"
CREATE INDEX IF NOT EXISTS idx_export_jobs_created ON export_jobs (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_clips_cleanup ON clips (file_size_bytes DESC) WHERE deleted_at IS NULL AND watched_at IS NULL AND is_favorite = 0;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TimeRangeMs;
    use tempfile::tempdir;

    #[test]
    fn upgrade_v5_preserves_existing_clips_and_stops_stale_automatic_retries() {
        let root = tempdir().unwrap();
        let path = root.path().join("game.mp4");
        let library = root.path().join("library.sqlite");
        std::fs::write(&path, b"vid").unwrap();
        let clip = NewClip {
            file_path: crate::normalize_clip_path(&path),
            file_size_bytes: 3,
            ..sample_clip()
        };
        let db = Database::open(&library).unwrap();
        let old = db.insert_clip(&clip).unwrap();
        db.conn
            .execute_batch(
                "DROP TABLE recovery_exclusions; DROP TABLE recovery_publications; DELETE FROM schema_migrations WHERE version=6;",
            )
            .unwrap();
        drop(db);

        let db = Database::open(&library).unwrap();
        assert_eq!(db.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert_eq!(db.get_clip(&old.id).unwrap().as_ref(), Some(&old));
        db.permanently_delete_clip(&old.id).unwrap();
        assert!(matches!(
            db.insert_capture(&clip, &[], &SaveOptions::default()),
            Err(DbError::CaptureConflict)
        ));
        assert!(db.insert_recovered_clip(&clip, None).unwrap().is_none());
        // A manual import still works.
        let reimported = db.insert_clip(&clip).unwrap();
        assert_ne!(old.id, reimported.id);
        db.permanently_delete_clip(&reimported.id).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(db.insert_recovered_clip(&clip, None).unwrap().is_none());
    }

    #[test]
    fn emptying_trash_while_a_drive_is_offline_does_not_resurrect_the_original() {
        let root = tempdir().unwrap();
        let path = root.path().join("away.mp4");
        let offline = root.path().join("offline.mp4");
        let old_backup = path.with_extension("session.mkv");
        std::fs::write(&path, b"old").unwrap();
        let db = Database::open_in_memory().unwrap();
        let mut clip = NewClip {
            file_path: crate::normalize_clip_path(&path),
            file_size_bytes: 3,
            health_json: r#"{"recording_interrupted":true}"#.into(),
            ..sample_clip()
        };
        let old = db.insert_clip(&clip).unwrap();
        assert!(db.soft_delete_clip(&old.id, 1).unwrap());
        std::fs::rename(&path, &offline).unwrap();
        assert!(db
            .permanently_delete_trashed_clip(&old.id, |_, _| Ok(()))
            .unwrap());
        std::fs::rename(&offline, &path).unwrap();
        let f = std::fs::File::create(&old_backup).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(12345))
            .unwrap();
        drop(f);
        assert!(db.recovery_excluded(&old_backup).unwrap());
        assert!(db.insert_recovered_clip(&clip, None).unwrap().is_none());
        std::fs::write(&path, b"new recording").unwrap();
        clip.file_size_bytes = 13;
        assert!(db.insert_recovered_clip(&clip, None).unwrap().is_some());
    }

    #[test]
    fn notification_reads_one_active_row_from_large_library() {
        let db = Database::open_in_memory().unwrap();
        assert!(db.newest_active_clip().unwrap().is_none());
        let clips: Vec<_> = (0..1200)
            .map(|i| NewClip {
                file_path: format!("game-{i}.mp4"),
                created_at: i / 2,
                ..sample_clip()
            })
            .collect();
        assert_eq!(db.insert_clips_batch(&clips).unwrap(), 1200);
        let start = std::time::Instant::now();
        let newest = db.newest_active_clip().unwrap().unwrap();
        println!("1200 clip notification query {:?}", start.elapsed());
        assert_eq!(newest.file_path, "game-1199.mp4");
        db.soft_delete_clip(&newest.id, 999).unwrap();
        assert_eq!(
            db.newest_active_clip().unwrap().unwrap().file_path,
            "game-1198.mp4"
        );
    }

    fn sample_clip() -> NewClip {
        NewClip {
            file_path: "E:\\Videos\\Valorant\\Valorant 2026.11.27 - 12.00.00.00.DVR.mp4".into(),
            drive_uuid: Some("VOL-1234".into()),
            game_name: "Valorant".into(),
            session_id: Some("sess-1".into()),
            created_at: 1_795_723_200,
            duration_ms: 45_000,
            width: 1920,
            height: 1080,
            fps: 60.0,
            codec: "hevc".into(),
            is_hdr: false,
            file_size_bytes: 64_000_000,
            tracks_json: r#"[{"index":0,"role":"game","label":"Game"}]"#.into(),
            health_json: r#"{"dropped_frames":0,"avg_fps":60.0}"#.into(),
        }
    }

    #[test]
    fn active_pages_skip_trash_and_keep_earlier_rows_with_identical_timestamps() {
        let db = Database::open_in_memory().unwrap();
        let mut rows = Vec::new();
        let mut input = sample_clip();
        for i in 0..540 {
            input.file_path = format!("C:/clips/replay{i}.mp4");
            input.created_at = 100 + (i % 2);
            rows.push(db.insert_clip(&input).unwrap());
        }
        let gone = rows.remove(7);
        assert!(db.soft_delete_clip(&gone.id, 123).unwrap());
        rows.sort_unstable_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
        let first = db.active_clip_page(None, 256).unwrap();
        assert_eq!(first, rows[..256]);
        let tail = first.last().unwrap();
        input.created_at += 1;
        input.file_path = "C:/clips/just-saved.mp4".into();
        db.insert_clip(&input).unwrap();
        let second = db
            .active_clip_page(Some((tail.created_at, &tail.id)), 256)
            .unwrap();
        assert_eq!(second, rows[256..512]);
        let tail = second.last().unwrap();
        assert_eq!(
            db.active_clip_page(Some((tail.created_at, &tail.id)), 256)
                .unwrap(),
            rows[512..]
        );
        assert_eq!(db.active_clip_page(None, u32::MAX).unwrap().len(), 512);
    }

    #[test]
    fn batch_deletion_counts_each_change_once_and_rolls_back_on_storage_errors() {
        let db = Database::open_in_memory().unwrap();
        let one = db.insert_clip(&sample_clip()).unwrap().id;
        let two = db
            .insert_clip(&NewClip {
                file_path: "C:/clips/second.mp4".into(),
                ..sample_clip()
            })
            .unwrap()
            .id;
        db.conn.execute_batch("CREATE TRIGGER reject_delete BEFORE UPDATE OF deleted_at ON clips
            WHEN OLD.file_path LIKE '%second.mp4' BEGIN SELECT RAISE(ABORT,'storage unavailable'); END;").unwrap();
        assert!(db.trash_clips(&[one.clone(), two.clone()], 123).is_err());
        assert!(db.list_trashed_clips().unwrap().is_empty());
        db.conn.execute_batch("DROP TRIGGER reject_delete").unwrap();
        assert!(db.toggle_favorite(&one).unwrap());
        assert_eq!(
            db.trash_clips(&[one.clone(), "absent".into(), one.clone()], 124)
                .unwrap(),
            vec![one.clone()]
        );
        assert!(db.toggle_favorite(&one).is_err());
        assert_eq!(db.trash_clips(&[one, two.clone()], 125).unwrap(), vec![two]);
    }

    #[test]
    fn snapshot_rolls_back_both_halves_and_rejects_relinked_or_trashed_media() {
        let db = Database::open_in_memory().unwrap();
        let clip = db.insert_clip(&sample_clip()).unwrap();
        let edit = ClipEditRecord {
            clip_id: clip.id.clone(),
            trim_start_ms: 350,
            trim_end_ms: Some(7000),
            middle_cuts_json: "[]".into(),
            track_settings_json: "{}".into(),
            crop_json: "{}".into(),
            updated_at: 20,
        };
        let captions = TranscriptRecord {
            clip_id: clip.id.clone(),
            segments_json: "[]".into(),
            full_text: "sample".into(),
            updated_at: 20,
        };
        let save = |path: &str| db.save_edit_snapshot(&clip.id, path, Some(&edit), Some(&captions));
        assert!(save("C:/clips/relinked.mp4").is_err());
        db.conn
            .execute_batch(
                "CREATE TRIGGER full_disk BEFORE INSERT ON transcripts
            BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        assert!(save(&clip.file_path).is_err());
        assert!(db.get_clip_edit(&clip.id).unwrap().is_none());
        assert!(db.get_transcript(&clip.id).unwrap().is_none());
        db.conn.execute_batch("DROP TRIGGER full_disk").unwrap();
        save(&clip.file_path).unwrap();
        assert_eq!(db.get_clip_edit(&clip.id).unwrap().as_ref(), Some(&edit));
        assert_eq!(
            db.get_transcript(&clip.id).unwrap().as_ref(),
            Some(&captions)
        );
        assert!(db.soft_delete_clip(&clip.id, 40).unwrap());
        assert!(save(&clip.file_path).is_err());
    }

    #[test]
    fn trash_cleanup_failure_preserves_row_and_shared_camera() {
        let db = Database::open_in_memory().unwrap();
        let mut input = sample_clip();
        input.file_path = "C:/clips/one.mp4".into();
        input.health_json=r#"{"facecam":{"id":"03d0a3ff-e466-4d0e-a153-20efce57685a","offset_ms":-125,"duration_ms":5125,"bytes":6}}"#.into();
        let clip = db.insert_clip(&input).unwrap();
        assert!(!db
            .permanently_delete_trashed_clip(&clip.id, |_, _| panic!("active clip"))
            .unwrap());
        db.soft_delete_clip(&clip.id, 42).unwrap();
        assert!(db
            .permanently_delete_trashed_clip(&clip.id, |_, keep| {
                assert!(!keep);
                Err("locked".into())
            })
            .is_err());
        assert_eq!(db.list_trashed_clips().unwrap()[0].id, clip.id);
        input.file_path = "C:/clips/two.mp4".into();
        let copy = db.insert_clip(&input).unwrap();
        assert!(db
            .permanently_delete_trashed_clip(&clip.id, |_, keep| {
                assert!(keep);
                Ok(())
            })
            .unwrap());
        db.soft_delete_clip(&copy.id, 43).unwrap();
        assert!(db
            .permanently_delete_trashed_clip(&copy.id, |_, keep| {
                assert!(!keep);
                Ok(())
            })
            .unwrap());
        assert!(db.list_trashed_clips().unwrap().is_empty());
    }

    #[test]
    fn case_folded_path_lookup_uses_an_index() {
        let db = Database::open_in_memory().expect("in-memory db");
        let plan: String = db
            .conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM clips WHERE LOWER(REPLACE(file_path, '/', '\\')) = LOWER(REPLACE(?1, '/', '\\')) LIMIT 1",
                params!["C:/a.mp4"],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(plan.contains("idx_clips_path_folded"), "{plan}");
    }

    #[test]
    fn export_history_is_capped() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db.insert_clip(&sample_clip()).expect("insert clip");
        for i in 0..(MAX_EXPORT_JOB_HISTORY + 20) {
            let job = db
                .enqueue_export_job(&clip.id, "discord_10mb", "/tmp/out.mp4", 1_000 + i)
                .expect("enqueue");
            db.update_export_job_status(&job.id, "completed", 100.0, None, 1_000 + i)
                .expect("done");
        }
        let running = db
            .enqueue_export_job(&clip.id, "discord_10mb", "/tmp/out.mp4", 5_000)
            .expect("enqueue");
        let jobs = db.list_export_jobs().expect("list");
        assert!(jobs.len() as i64 <= MAX_EXPORT_JOB_HISTORY + 1);
        assert!(jobs.iter().any(|j| j.id == running.id));
    }

    #[test]
    fn wal_mode_enabled_on_disk_database() {
        let dir = tempdir().expect("tempdir");
        let db = Database::open(&dir.path().join("library.db")).expect("open");
        assert_eq!(db.journal_mode().expect("journal").to_lowercase(), "wal");
        assert_eq!(db.schema_version().expect("version"), LATEST_SCHEMA_VERSION);
    }

    #[test]
    fn fts5_handles_punctuation_deleted_bookmarks_and_trashed_clips() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db.insert_clip(&sample_clip()).expect("insert clip");

        let bm = db
            .add_bookmark(&clip.id, 12_000, "insane cs-go 1v5 clutch!", "manual")
            .expect("bookmark");
        // Special characters & unbalanced quotes must never crash FTS5
        for tricky in ["\"unbalanced", "cs-go", "12:30", "OR", "*+-()"] {
            let _ = db.search_fts(tricky, 20).expect("fts5 must not error");
        }
        assert_eq!(db.search_fts("clutch", 10).expect("hit").len(), 1);

        // Deleting bookmark removes its FTS row cleanly
        assert!(db.delete_bookmark(&bm.id).expect("delete bm"));
        assert!(db
            .search_fts("clutch", 10)
            .expect("deleted bm gone")
            .is_empty());

        // Soft-deleted clip must not appear in live search
        db.upsert_transcript(&TranscriptRecord {
            clip_id: clip.id.clone(),
            segments_json: "[]".into(),
            full_text: "nice shot buddy".into(),
            updated_at: 1_795_723_220,
        })
        .expect("transcript");
        assert_eq!(db.search_fts("buddy", 10).expect("active hit").len(), 1);
        assert!(db
            .soft_delete_clip(&clip.id, 1_795_723_300)
            .expect("soft del"));
        assert!(db
            .search_fts("buddy", 10)
            .expect("trashed excluded")
            .is_empty());
    }

    #[test]
    fn storage_includes_camera_bytes_once_and_retains_the_original_file_size() {
        let db = Database::open_in_memory().unwrap();
        let mut paired = sample_clip();
        paired.health_json=r#"{"facecam":{"id":"296baa55-5315-4af2-b09c-46b9bf445c54","bytes":800000,"offset_ms":75,"duration_ms":44925}}"#.into();
        let row = db.insert_clip(&paired).unwrap();
        assert_eq!(row.file_size_bytes, 64_000_000);
        let mut old = sample_clip();
        old.file_path = "old.mp4".into();
        old.health_json = r#"{"facecam":"#.into();
        db.insert_clip(&old).unwrap();
        assert_eq!(db.storage_breakdown().unwrap()[0].total_bytes, 128_800_000);
        db.soft_delete_clip(&row.id, 123).unwrap();
        assert_eq!(db.storage_breakdown().unwrap()[0].total_bytes, 64_000_000);
        db.restore_clip(&row.id).unwrap();
        let usage = db.storage_breakdown().unwrap();
        assert_eq!(
            (usage[0].clip_count, usage[0].total_bytes),
            (2, 128_800_000)
        );
    }

    #[test]
    fn clip_lifecycle_collections_tags_relink_and_fts() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db.insert_clip(&sample_clip()).expect("insert clip");

        let breakdown = db.storage_breakdown().expect("breakdown");
        assert_eq!(breakdown.len(), 1);
        assert_eq!(breakdown[0].total_bytes, 64_000_000);

        let cleanup = db
            .list_cleanup_candidates(clip.created_at + 100)
            .expect("cleanup");
        assert_eq!(cleanup.len(), 1);

        let col = db
            .create_collection("Best Aces", 1_795_723_205)
            .expect("collection");
        db.add_clip_to_collection(&col.id, &clip.id, 1_795_723_206)
            .expect("add to col");
        assert_eq!(db.list_collection_clip_ids(&col.id).expect("ids").len(), 1);
        assert_eq!(db.list_collections().expect("cols")[0].clip_count, 1);
        assert!(db.create_collection(" best aces ", 1).is_err());
        db.rename_collection(&col.id, "Aces").expect("rename");
        assert_eq!(db.list_collections().expect("cols")[0].name, "Aces");
        db.remove_clip_from_collection(&col.id, &clip.id)
            .expect("remove");
        assert!(db
            .list_collection_clip_ids(&col.id)
            .expect("ids")
            .is_empty());
        db.add_clip_to_collection(&col.id, &clip.id, 1_795_723_207)
            .expect("re-add");

        let tag = db.upsert_tag("Alex", "squad").expect("tag");
        db.tag_clip(&clip.id, &tag.id).expect("tag clip");
        assert_eq!(db.list_clip_tags(&clip.id).expect("clip tags").len(), 1);

        let relinked = db
            .relink_drive_prefix("VOL-1234", "E:\\", "F:\\")
            .expect("relink");
        assert_eq!(relinked, 1);
        assert!(db
            .get_clip(&clip.id)
            .expect("get")
            .unwrap()
            .file_path
            .starts_with("F:\\"));

        db.upsert_clip_edit(&ClipEditRecord {
            clip_id: clip.id.clone(),
            trim_start_ms: 1500,
            trim_end_ms: Some(25_000),
            middle_cuts_json: "[]".into(),
            track_settings_json: "{}".into(),
            crop_json: "{}".into(),
            updated_at: 1_795_723_210,
        })
        .expect("upsert edit");

        assert!(db
            .list_cleanup_candidates(clip.created_at + 100)
            .expect("cleanup2")
            .is_empty());

        let job = db
            .enqueue_export_job(&clip.id, "discord_10mb", "/tmp/out.mp4", 1_795_723_230)
            .expect("enqueue export");
        assert_eq!(job.status, "queued");
        assert!(db
            .update_export_job_status(&job.id, "running", 25.0, None, 1_795_723_235)
            .expect("running"));
        let paused = db
            .enqueue_export_job(&clip.id, "discord_10mb", "/tmp/paused.mp4", 1_795_723_236)
            .unwrap();
        db.update_export_job_status(
            &paused.id,
            "paused",
            0.0,
            Some("Waiting for the game to close"),
            1_795_723_237,
        )
        .unwrap();
        assert_eq!(db.reset_stuck_export_jobs(1_795_723_240).expect("reset"), 2);
        assert!(db
            .list_export_jobs()
            .unwrap()
            .iter()
            .all(|j| j.status == "failed"));
        assert_eq!(db.reset_stuck_export_jobs(1_795_723_241).unwrap(), 0);

        assert!(db
            .soft_delete_clip(&clip.id, 1_795_723_300)
            .expect("soft delete"));
        assert!(db.list_clips(false).expect("active clips").is_empty());
        assert_eq!(db.list_trashed_clips().expect("trashed").len(), 1);
        assert!(db.restore_clip(&clip.id).expect("restore"));
        assert_eq!(db.list_clips(false).expect("restored").len(), 1);
    }

    #[test]
    fn insert_clip_with_bookmarks_indexes_fts_and_replace_preserves_surviving_bookmarks() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db
            .insert_clip_with_bookmarks(
                &NewClip {
                    file_path: "C:\\Clips\\Valorant\\bm_test.mp4".into(),
                    drive_uuid: None,
                    game_name: "Valorant".into(),
                    session_id: None,
                    created_at: 1_795_724_000,
                    duration_ms: 20_000,
                    width: 1920,
                    height: 1080,
                    fps: 60.0,
                    codec: "h264".into(),
                    is_hdr: false,
                    file_size_bytes: 5_000_000,
                    tracks_json: "[]".into(),
                    health_json: "{}".into(),
                },
                &[
                    (
                        2_000,
                        "early ace clutch".into(),
                        "manual".into(),
                        1_795_724_000,
                    ),
                    (
                        15_000,
                        "late whiff moment".into(),
                        "voice".into(),
                        1_795_724_000,
                    ),
                ],
            )
            .expect("insert_clip_with_bookmarks")
            .expect("clip inserted");

        // Standalone punctuation in query must not zero out FTS5 hits
        let hits = db.search_fts("early - clutch", 10).expect("fts punct");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].clip_id, clip.id);

        // Replacing clip with shorter duration (10s) without trim_context prunes the 15s bookmark
        // & its FTS entry, while keeping the 2s bookmark searchable in FTS5!
        assert!(db
            .update_clip_after_replace(
                &clip.id, 10_000, 1920, 1080, 60.0, "h264", false, 2_500_000, "[]", None,
            )
            .expect("replace"));
        let surviving_bms = db.list_bookmarks(&clip.id).expect("bms");
        assert_eq!(surviving_bms.len(), 1);
        assert_eq!(surviving_bms[0].note, "early ace clutch");
        assert_eq!(db.search_fts("early", 10).expect("fts early").len(), 1);
        assert!(db.search_fts("whiff", 10).expect("fts whiff").is_empty());
    }

    #[test]
    fn update_clip_after_replace_remaps_bookmarks_across_leading_trim_and_middle_cut() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db
            .insert_clip_with_bookmarks(
                &NewClip {
                    file_path: "C:\\Clips\\Valorant\\remap_test.mp4".into(),
                    drive_uuid: None,
                    game_name: "Valorant".into(),
                    session_id: None,
                    created_at: 1_795_725_000,
                    duration_ms: 20_000,
                    width: 1920,
                    height: 1080,
                    fps: 60.0,
                    codec: "h264".into(),
                    is_hdr: false,
                    file_size_bytes: 5_000_000,
                    tracks_json: "[]".into(),
                    health_json: "{}".into(),
                },
                &[
                    (1_000, "before trim start".into(), "manual".into(), 1),
                    (5_000, "first kept segment".into(), "manual".into(), 2),
                    (9_000, "inside middle cut".into(), "manual".into(), 3),
                    (14_000, "after middle cut".into(), "voice".into(), 4),
                    (19_000, "after trim end".into(), "manual".into(), 5),
                ],
            )
            .expect("insert")
            .expect("clip");

        let caption = serde_json::json!([{"id":1,"start_ms":6000,"end_ms":14000,
            "text":"left SECRET right","words":[
                {"text":"left","start_ms":6000,"end_ms":7000},
                {"text":"SECRET","start_ms":9100,"end_ms":11600},
                {"text":"right","start_ms":12100,"end_ms":13500}]}]);
        db.upsert_transcript(&TranscriptRecord {
            clip_id: clip.id.clone(),
            segments_json: caption.to_string(),
            full_text: "left SECRET right".into(),
            updated_at: 1,
        })
        .unwrap();
        assert_eq!(db.search_fts("SECRET", 10).unwrap().len(), 1);

        // Keep [3000, 8000] (5000ms) and [12000, 17000] (5000ms) -> 10_000ms output.
        let edit = ClipEditPayload {
            trim_start_ms: 3_000,
            trim_end_ms: Some(17_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 8_000,
                end_ms: 12_000,
            }],
            ..ClipEditPayload::default()
        };
        assert!(db
            .update_clip_after_replace(
                &clip.id,
                10_000,
                1920,
                1080,
                60.0,
                "h264",
                false,
                2_500_000,
                "[]",
                Some((&edit, 20_000)),
            )
            .expect("replace"));

        let bms = db.list_bookmarks(&clip.id).expect("bms");
        assert_eq!(bms.len(), 2);
        assert_eq!(bms[0].note, "first kept segment");
        assert_eq!(bms[0].timestamp_ms, 2_000); // 5000 - 3000
        assert_eq!(bms[1].note, "after middle cut");
        assert_eq!(bms[1].timestamp_ms, 7_000); // 5000 (first segment) + (14000 - 12000)

        assert_eq!(db.search_fts("kept", 10).expect("fts kept").len(), 1);
        assert_eq!(db.search_fts("after", 10).expect("fts after").len(), 1);
        assert!(db.search_fts("inside", 10).expect("fts cut").is_empty());
        let transcript = db.get_transcript(&clip.id).unwrap().unwrap();
        assert_eq!(transcript.full_text, "left right");
        assert!(!transcript.segments_json.contains("SECRET"));
        assert!(db.search_fts("SECRET", 10).unwrap().is_empty());
        assert!(db.search_fts("before", 10).expect("fts before").is_empty());
    }

    #[test]
    fn rename_clip_persists_title_and_indexes_in_fts() {
        let db = Database::open_in_memory().expect("db");
        let clip = db
            .insert_clip(&NewClip {
                file_path: "C:\\Clips\\Valorant\\ace.mp4".into(),
                drive_uuid: None,
                game_name: "Valorant".into(),
                session_id: None,
                created_at: 1_795_725_100,
                duration_ms: 15_000,
                width: 2560,
                height: 1440,
                fps: 60.0,
                codec: "h264".into(),
                is_hdr: false,
                file_size_bytes: 12_000_000,
                tracks_json: "[]".into(),
                health_json: "{}".into(),
            })
            .expect("insert");
        assert_eq!(clip.title, None);

        assert!(db
            .rename_clip(&clip.id, Some("Clutch 1v5 Ace"))
            .expect("rename"));
        let reloaded = db.get_clip(&clip.id).expect("get").expect("present");
        assert_eq!(reloaded.title.as_deref(), Some("Clutch 1v5 Ace"));
        assert_eq!(db.search_fts("Clutch", 10).expect("fts").len(), 1);

        // Clearing title resets back to None and removes title FTS entry.
        assert!(db.rename_clip(&clip.id, Some("   ")).expect("clear"));
        let cleared = db.get_clip(&clip.id).expect("get").expect("present");
        assert_eq!(cleared.title, None);
        assert!(db.search_fts("Clutch", 10).expect("fts cleared").is_empty());
    }
}
