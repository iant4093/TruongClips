//! Keep a deliberate removal separate from an interrupted capture.
//! These markers only affect automatic discovery. File imports stay explicit.
use super::{clip_path_key, ClipRecord, Database, DbError};
use rusqlite::{params, OptionalExtension};
use std::path::Path;

fn identity(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let nanos = |time: std::time::SystemTime| {
        time.duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    };
    let modified = nanos(meta.modified().ok()?);
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let file_id = nanos(meta.created().ok()?).to_string();
    Some(format!("{file_id}:{modified}:{}", meta.len()))
}

impl Database {
    pub fn recovery_excluded(&self, path: &Path) -> Result<bool, DbError> {
        let key = clip_path_key(&crate::normalize_clip_path(path));
        let prior: Option<String> = self
            .conn
            .query_row(
                "SELECT file_identity FROM recovery_exclusions WHERE path_key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(prior.is_some_and(|stamp| identity(path).is_none_or(|id| id == stamp)))
    }

    pub(super) fn exclude_recovery(&self, path: &Path) -> Result<(), DbError> {
        if let Some(stamp) = identity(path) {
            self.conn.execute(
                "INSERT INTO recovery_exclusions(path_key,file_identity) VALUES (?1,?2)
                 ON CONFLICT(path_key) DO UPDATE SET file_identity=excluded.file_identity",
                params![clip_path_key(&crate::normalize_clip_path(path)), stamp],
            )?;
        }
        Ok(())
    }

    pub(super) fn exclude_legacy_backup(&self, clip: &ClipRecord) -> Result<(), DbError> {
        let path = Path::new(&clip.file_path);
        // Older versions retained the original Matroska backup on recovery
        // without recording its identity. Never delete a sibling file.
        if serde_json::from_str::<serde_json::Value>(&clip.health_json)
            .is_ok_and(|health| health["recording_interrupted"] == true)
        {
            let backup = path.with_extension("session.mkv");
            let key = clip_path_key(&crate::normalize_clip_path(&backup));
            let known: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM recovery_exclusions WHERE path_key=?1)",
                [key],
                |r| r.get(0),
            )?;
            if !known
                && std::fs::symlink_metadata(&backup)
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| {
                        std::fs::symlink_metadata(path)
                            .and_then(|m| m.modified())
                            .is_ok_and(|dest| t <= dest)
                    })
            {
                self.exclude_recovery(&backup)?;
            }
        }
        Ok(())
    }
}
