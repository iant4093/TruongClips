use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

pub const LATEST_SCHEMA_VERSION: i64 = 1;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error opening database: {0}")]
    Io(#[from] std::io::Error),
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
}

#[derive(Debug, Clone)]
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

impl Database {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.configure_pragmas(false)?;
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.configure_pragmas(true)?;
        db.migrate()?;
        Ok(db)
    }

    fn configure_pragmas(&self, in_memory: bool) -> Result<(), DbError> {
        if !in_memory {
            let _: String = self
                .conn
                .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
        }
        self.conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;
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
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );",
        )?;

        let current = self.schema_version()?;
        if current < 1 {
            self.conn.execute_batch(MIGRATION_V1)?;
            self.conn.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, strftime('%s','now'))",
                params![1i64],
            )?;
        }
        Ok(())
    }

    pub fn insert_clip(&self, clip: &NewClip) -> Result<ClipRecord, DbError> {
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
                clip.duration_ms,
                clip.width,
                clip.height,
                clip.fps,
                clip.codec,
                i32::from(clip.is_hdr),
                clip.file_size_bytes,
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
            duration_ms: clip.duration_ms,
            width: clip.width,
            height: clip.height,
            fps: clip.fps,
            codec: clip.codec.clone(),
            is_hdr: clip.is_hdr,
            file_size_bytes: clip.file_size_bytes,
            cover_frame_ms: None,
            tracks_json: clip.tracks_json.clone(),
            health_json: clip.health_json.clone(),
            watched_at: None,
            is_favorite: false,
            deleted_at: None,
        })
    }

    pub fn list_clips(&self, include_deleted: bool) -> Result<Vec<ClipRecord>, DbError> {
        let sql = if include_deleted {
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
             FROM clips
             ORDER BY created_at DESC"
        } else {
            "SELECT id, file_path, drive_uuid, game_name, session_id, created_at,
                    duration_ms, width, height, fps, codec, is_hdr, file_size_bytes,
                    cover_frame_ms, tracks_json, health_json, watched_at, is_favorite, deleted_at
             FROM clips
             WHERE deleted_at IS NULL
             ORDER BY created_at DESC"
        };

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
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
            })
        })?;

        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn soft_delete_clip(&self, clip_id: &str, deleted_at: i64) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
            params![deleted_at, clip_id],
        )?;
        Ok(updated > 0)
    }

    pub fn restore_clip(&self, clip_id: &str) -> Result<bool, DbError> {
        let updated = self.conn.execute(
            "UPDATE clips SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL",
            params![clip_id],
        )?;
        Ok(updated > 0)
    }

    pub fn upsert_clip_edit(&self, edit: &ClipEditRecord) -> Result<(), DbError> {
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
                edit.trim_start_ms,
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
        self.conn.execute(
            "INSERT INTO bookmarks (id, clip_id, timestamp_ms, note, source)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, clip_id, timestamp_ms, note, source],
        )?;
        self.conn.execute(
            "INSERT INTO transcripts_fts (clip_id, source_kind, body) VALUES (?1, 'bookmark', ?2)",
            params![clip_id, note],
        )?;
        Ok(BookmarkRecord {
            id,
            clip_id: clip_id.to_string(),
            timestamp_ms,
            note: note.to_string(),
            source: source.to_string(),
        })
    }

    pub fn upsert_transcript(&self, record: &TranscriptRecord) -> Result<(), DbError> {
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
        self.conn.execute(
            "INSERT INTO transcripts_fts (clip_id, source_kind, body) VALUES (?1, 'transcript', ?2)",
            params![record.clip_id, record.full_text],
        )?;
        Ok(())
    }

    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<LibrarySearchHit>, DbError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT clip_id, source_kind, snippet(transcripts_fts, 2, '[', ']', '...', 12)
             FROM transcripts_fts
             WHERE transcripts_fts MATCH ?1
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![trimmed, limit as i64], |row| {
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

    pub fn list_export_jobs(&self) -> Result<Vec<ExportJobRecord>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, clip_id, preset, output_path, status, progress_pct,
                    error_message, created_at, updated_at
             FROM export_jobs
             ORDER BY created_at ASC",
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_clip() -> NewClip {
        NewClip {
            file_path: "/Videos/Valorant/Valorant 2026.11.27 - 12.00.00.00.DVR.mp4".into(),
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
    fn wal_mode_enabled_on_disk_database() {
        let dir = tempdir().expect("tempdir");
        let db = Database::open(&dir.path().join("library.db")).expect("open");
        assert_eq!(db.journal_mode().expect("journal").to_lowercase(), "wal");
        assert_eq!(db.schema_version().expect("version"), LATEST_SCHEMA_VERSION);
    }

    #[test]
    fn clip_lifecycle_fts_and_export_queue() {
        let db = Database::open_in_memory().expect("in-memory db");
        let clip = db.insert_clip(&sample_clip()).expect("insert clip");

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

        db.add_bookmark(&clip.id, 12_000, "insane clutch ace", "manual")
            .expect("bookmark");
        db.upsert_transcript(&TranscriptRecord {
            clip_id: clip.id.clone(),
            segments_json: r#"[{"start":10.0,"end":12.5,"text":"nice shot buddy"}]"#.into(),
            full_text: "nice shot buddy".into(),
            updated_at: 1_795_723_220,
        })
        .expect("transcript");

        let hits = db.search_fts("clutch", 10).expect("fts bookmark");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_kind, "bookmark");

        let hits2 = db.search_fts("buddy", 10).expect("fts transcript");
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].source_kind, "transcript");

        let job = db
            .enqueue_export_job(&clip.id, "discord_10mb", "/tmp/out.mp4", 1_795_723_230)
            .expect("enqueue export");
        assert_eq!(job.status, "queued");
        assert_eq!(db.list_export_jobs().expect("list jobs").len(), 1);

        assert!(db
            .soft_delete_clip(&clip.id, 1_795_723_300)
            .expect("soft delete"));
        assert!(db.list_clips(false).expect("active clips").is_empty());
        assert_eq!(db.list_clips(true).expect("all clips").len(), 1);
        assert!(db.restore_clip(&clip.id).expect("restore"));
        assert_eq!(db.list_clips(false).expect("restored").len(), 1);
    }
}
