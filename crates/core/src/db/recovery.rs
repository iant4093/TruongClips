//! Keep a deliberate removal separate from an interrupted capture.
//! These markers only affect automatic discovery. File imports stay explicit.
use super::{clip_path_key, ClipRecord, Database, DbError};
use rusqlite::{params, OptionalExtension};
use std::path::Path;

fn nanos(time: std::time::SystemTime) -> u128 {
    time.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

pub fn file_identity(meta: &std::fs::Metadata) -> std::io::Result<String> {
    let modified = nanos(meta.modified()?);
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let file_id = nanos(meta.created()?).to_string();
    Ok(format!("{file_id}:{modified}:{}", meta.len()))
}

fn identity(path: &Path) -> std::io::Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("Expected a regular recording file"));
    }
    file_identity(&meta)
}

fn key(path: &Path) -> String {
    clip_path_key(&crate::normalize_clip_path(path))
}

impl Database {
    pub fn recovery_excluded(&self, path: &Path) -> Result<bool, DbError> {
        let key = key(path);
        let prior: Option<String> = self
            .conn
            .query_row(
                "SELECT file_identity FROM recovery_exclusions WHERE path_key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(stamp) = prior else {
            return Ok(false);
        };
        if let Some(offline) = stamp.strip_prefix("offline:") {
            let Some((size, removed)) = offline.split_once(':') else {
                return Ok(true);
            };
            let meta = std::fs::symlink_metadata(path)?;
            return Ok(size.parse::<u64>().is_ok_and(|n| n == 0 || meta.len() == n)
                && removed
                    .parse::<u128>()
                    .is_ok_and(|at| meta.modified().is_ok_and(|t| nanos(t) <= at)));
        }
        Ok(identity(path)? == stamp)
    }

    fn mark_excluded(&self, path: &Path, stamp: &str) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT INTO recovery_exclusions(path_key,file_identity) VALUES (?1,?2)
             ON CONFLICT(path_key) DO UPDATE SET file_identity=excluded.file_identity",
            params![key(path), stamp],
        )?;
        Ok(())
    }

    pub(super) fn exclude_original(&self, clip: &ClipRecord) -> Result<(), DbError> {
        let path = Path::new(&clip.file_path);
        let stamp = identity(path).unwrap_or_else(|_| {
            // Empty Trash can deliberately keep a video on a disconnected
            // drive. Ignore that old file, not a new capture in its place.
            format!(
                "offline:{}:{}",
                clip.file_size_bytes.max(0),
                nanos(std::time::SystemTime::now())
            )
        });
        self.mark_excluded(path, &stamp)
    }

    pub(super) fn exclude_recovery(&self, path: &Path) -> Result<(), DbError> {
        self.mark_excluded(path, &identity(path)?)?;
        self.forget_publication(path)
    }

    /// Journal the verified output before its no-clobber rename. A crash
    /// between publication and indexing must not strand a named recording.
    pub fn record_publication(&self, source: &Path, output: &Path) -> Result<(), DbError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO recovery_publications
             (source_key,source_identity,output_identity) VALUES (?1,?2,?3)",
            params![key(source), identity(source)?, identity(output)?],
        )?;
        Ok(())
    }

    pub fn published_by_recovery(&self, source: &Path, output: &Path) -> Result<bool, DbError> {
        let pair: Option<(String, String)> = self.conn.query_row(
            "SELECT source_identity,output_identity FROM recovery_publications WHERE source_key=?1",
            [key(source)],
            |r| Ok((r.get(0)?, r.get(1)?))
        ).optional()?;
        let Some((old, new)) = pair else {
            return Ok(false);
        };
        Ok(identity(source)? == old && identity(output)? == new)
    }

    pub fn forget_publication(&self, source: &Path) -> Result<(), DbError> {
        self.conn.execute(
            "DELETE FROM recovery_publications WHERE source_key=?1",
            [key(source)],
        )?;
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
            if !known && !path.exists() && !backup.exists() {
                // An older recovery may have left its original on the same
                // disconnected drive. A later recording gets a newer time.
                self.mark_excluded(
                    &backup,
                    &format!("offline:0:{}", nanos(std::time::SystemTime::now())),
                )?;
            } else if !known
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
