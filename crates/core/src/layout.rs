//! Where TruongClips keeps its own files, and the one-time move to the shared layout.
//!
//! Every Truong desktop app keeps one folder named after itself, in Application Support on
//! macOS and in Local AppData on Windows, holding `settings.json`, `data/` (things that can't be
//! rebuilt: the clip library, fonts, caption models), `cache/` (the replay buffer, previews and
//! other files that are rebuilt on demand) and `logs/`. Saved clips stay in Movies or Videos.
//!
//! Older versions kept everything in one folder named after the old app id
//! (`com.truong.TruongClips` on macOS, `truong\TruongClips\data` on Windows). [`move_to_standard`]
//! moves it once, while the recorder is stopped: big folders are renamed in place (instant, no
//! extra space), the library database and settings are copied and checked, and every step is
//! undone if one fails, in which case the old folder keeps being used until the next start. The
//! old copies of the settings and library are kept for 30 days, then removed.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use directories::{BaseDirs, ProjectDirs};

/// The folder name the app uses in Application Support / Local AppData.
pub const APP_FOLDER: &str = "TruongClips";
/// Written in the new folder once the move (or a fresh start) is complete.
/// Written last: the only sign the move finished (TruongLauncher reads it too).
const DONE_MARKER: &str = "layout.json";
const LAYOUT_VERSION: u32 = 1;
/// Present in the new folder while one process is moving files.
const LOCK_FILE: &str = ".moving";
/// Written in the old folder after a move, with the time of the move, for the 30-day clean-up.
const MOVED_MARKER: &str = ".moved-to-new-folder";
const KEEP_OLD_COPIES: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A lock older than this was left by a process that stopped mid-move.
const STALE_LOCK: Duration = Duration::from_secs(10 * 60);

/// The files of one layout. In the legacy layout everything shares one folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub home: PathBuf,
    pub settings_file: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub legacy: bool,
}

impl Layout {
    pub fn standard(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            settings_file: home.join("settings.json"),
            data_dir: home.join("data"),
            cache_dir: home.join("cache"),
            logs_dir: home.join("logs"),
            legacy: false,
        }
    }

    pub fn legacy(dir: &Path) -> Self {
        Self {
            home: dir.to_path_buf(),
            settings_file: dir.join("config.json"),
            data_dir: dir.to_path_buf(),
            cache_dir: dir.to_path_buf(),
            logs_dir: dir.join("logs"),
            legacy: true,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("library.db")
    }
}

/// `~/Library/Application Support/TruongClips` on macOS, `%LOCALAPPDATA%\TruongClips` on Windows.
pub fn standard_home() -> PathBuf {
    BaseDirs::new()
        .map(|d| d.data_local_dir().join(APP_FOLDER))
        .unwrap_or_else(|| std::env::temp_dir().join(APP_FOLDER))
}

/// The folder older versions used.
pub fn legacy_home() -> Option<PathBuf> {
    ProjectDirs::from("com", "truong", "TruongClips").map(|d| d.data_local_dir().to_path_buf())
}

static ACTIVE: OnceLock<Layout> = OnceLock::new();

/// The layout this process uses. Decided once; call [`move_to_standard`] before the first use.
pub fn active() -> &'static Layout {
    ACTIVE.get_or_init(|| resolve(&standard_home(), legacy_home().as_deref()))
}

/// The logs folder, without fixing the layout for this process (so an early error line
/// can't stop [`move_to_standard`] from taking effect).
pub fn logs_dir_now() -> PathBuf {
    match ACTIVE.get() {
        Some(layout) => layout.logs_dir.clone(),
        None => resolve(&standard_home(), legacy_home().as_deref()).logs_dir,
    }
}

fn is_current(home: &Path) -> bool {
    fs::read(home.join(DONE_MARKER))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("version").and_then(serde_json::Value::as_u64))
        .is_some_and(|v| v >= u64::from(LAYOUT_VERSION))
}

fn layout_record() -> String {
    serde_json::json!({ "version": LAYOUT_VERSION, "moved_at": now_secs(), "backups": [] })
        .to_string()
}

/// Removes this layout's own bookkeeping files from `home` (used when deleting app data).
pub fn forget_markers(home: &Path) {
    for name in [DONE_MARKER, LOCK_FILE] {
        let _ = fs::remove_file(home.join(name));
    }
}

/// True when an old folder still holds data that hasn't been moved to the new one.
pub fn needs_move() -> bool {
    let home = standard_home();
    if is_current(&home) {
        return false;
    }
    legacy_home().is_some_and(|old| old != home && has_legacy_data(&old))
}

fn has_legacy_data(dir: &Path) -> bool {
    dir.join("config.json").is_file() || dir.join("library.db").is_file()
}

fn resolve(home: &Path, legacy: Option<&Path>) -> Layout {
    if is_current(home) {
        return Layout::standard(home);
    }
    match legacy {
        // Not moved yet (or the move failed): keep using the old folder as it is.
        Some(old) if old != home && has_legacy_data(old) => Layout::legacy(old),
        _ => Layout::standard(home),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MoveOutcome {
    /// Already on the new layout, or nothing to move (a new install).
    NothingToMove,
    Moved,
    /// Another process is moving the files right now.
    Busy,
    /// The move failed and was undone; the old folder is still used.
    Failed(String),
}

/// Moves the old folder's contents to the shared layout once. Call only while the recorder is
/// stopped and before [`active`] is first used in this process.
pub fn move_to_standard() -> MoveOutcome {
    move_between(&standard_home(), legacy_home().as_deref())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn move_between(home: &Path, legacy: Option<&Path>) -> MoveOutcome {
    if is_current(home) {
        if let Some(old) = legacy {
            remove_old_copies_after_keep_period(old);
        }
        return MoveOutcome::NothingToMove;
    }
    let Some(old) = legacy.filter(|o| *o != home && has_legacy_data(o)) else {
        // A new install: mark the new layout as in use.
        if fs::create_dir_all(home).is_ok() {
            let _ = write_file_synced(&home.join(DONE_MARKER), layout_record().as_bytes());
        }
        return MoveOutcome::NothingToMove;
    };
    if let Err(e) = fs::create_dir_all(home) {
        return MoveOutcome::Failed(format!("Couldn't create {}: {e}", home.display()));
    }
    let Some(_lock) = MoveLock::acquire(home) else {
        // Another process is moving the files: wait for it (bounded), then report what it did.
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(200));
            if is_current(home) {
                return MoveOutcome::Moved;
            }
            if !home.join(LOCK_FILE).exists() {
                break;
            }
        }
        return MoveOutcome::Busy;
    };
    if is_current(home) {
        return MoveOutcome::Moved;
    }

    let mut undo = Undo::default();
    match run_move(old, home, &mut undo) {
        Ok(()) => {
            let stamp = now_secs().to_string();
            if let Err(e) = write_file_synced(&home.join(DONE_MARKER), layout_record().as_bytes()) {
                undo.run();
                return MoveOutcome::Failed(format!("Couldn't finish the move: {e}"));
            }
            let _ = write_file_synced(&old.join(MOVED_MARKER), stamp.as_bytes());
            // The replay buffer and live snapshots are only ever temporary: free their space now.
            for transient in ["ring_segments", "live_snapshots"] {
                let p = old.join(transient);
                if is_real_dir(&p) {
                    let _ = fs::remove_dir_all(p);
                }
            }
            MoveOutcome::Moved
        }
        Err(e) => {
            undo.run();
            MoveOutcome::Failed(e)
        }
    }
}

fn run_move(old: &Path, home: &Path, undo: &mut Undo) -> Result<(), String> {
    let new = Layout::standard(home);
    for dir in [&new.data_dir, &new.cache_dir, &new.logs_dir] {
        if !dir.exists() {
            fs::create_dir_all(dir)
                .map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
            undo.created_dirs.push(dir.clone());
        }
    }

    // Settings: copied, then read back and parsed before it counts.
    let old_settings = old.join("config.json");
    if old_settings.is_file() {
        let bytes = fs::read(&old_settings).map_err(|e| format!("Couldn't read settings: {e}"))?;
        if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
            return Err("The old settings file isn't valid; left where it is".into());
        }
        copy_checked(&bytes, &new.settings_file, undo)?;
    }

    // Clip library: a consistent copy through SQLite, then checked table by table.
    let old_db = old.join("library.db");
    if old_db.is_file() {
        copy_database_checked(&old_db, &new.db_path(), undo)?;
    }

    // Big folders that can't be rebuilt: renamed in place.
    for name in ["fonts", "models"] {
        let from = old.join(name);
        if is_real_dir(&from) {
            let to = new.data_dir.join(name);
            rename_dir(&from, &to, undo)?;
        }
    }
    // Saved stills and sound previews are rebuilt if they can't be moved, so a failure here
    // doesn't stop the move.
    let previews = old.join("previews");
    if is_real_dir(&previews) {
        let _ = rename_dir(&previews, &new.cache_dir.join("previews"), undo);
    }
    // A Mac update in progress leaves this note; the new version reads it from the data folder.
    let note = old.join("post_update_relaunch");
    if note.is_file() && !new.data_dir.join("post_update_relaunch").exists() {
        let _ = fs::rename(&note, new.data_dir.join("post_update_relaunch"));
    }
    Ok(())
}

fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn rename_dir(from: &Path, to: &Path, undo: &mut Undo) -> Result<(), String> {
    if to.exists() {
        return Err(format!("{} already exists", to.display()));
    }
    fs::rename(from, to).map_err(|e| format!("Couldn't move {}: {e}", from.display()))?;
    undo.renamed.push((to.to_path_buf(), from.to_path_buf()));
    Ok(())
}

fn write_file_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

fn copy_checked(bytes: &[u8], to: &Path, undo: &mut Undo) -> Result<(), String> {
    let tmp = to.with_extension("moving");
    write_file_synced(&tmp, bytes).map_err(|e| format!("Couldn't write {}: {e}", tmp.display()))?;
    undo.created_files.push(tmp.clone());
    let back = fs::read(&tmp).map_err(|e| format!("Couldn't read back {}: {e}", tmp.display()))?;
    if back != bytes {
        return Err(format!("{} didn't copy correctly", to.display()));
    }
    if to.exists() {
        return Err(format!("{} already exists", to.display()));
    }
    fs::rename(&tmp, to).map_err(|e| format!("Couldn't place {}: {e}", to.display()))?;
    undo.created_files.push(to.to_path_buf());
    Ok(())
}

/// Row counts of every table, to check a copied database against its source.
fn table_counts(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let quoted = name.replace('"', "\"\"");
        let n: i64 = conn.query_row(&format!("SELECT count(*) FROM \"{quoted}\""), [], |r| {
            r.get(0)
        })?;
        out.push((name, n));
    }
    Ok(out)
}

fn copy_database_checked(from: &Path, to: &Path, undo: &mut Undo) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags};
    if to.exists() {
        return Err(format!("{} already exists", to.display()));
    }
    let tmp = to.with_extension("moving");
    let _ = fs::remove_file(&tmp);
    let src = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("Couldn't open the clip library: {e}"))?;
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| "The new folder's path isn't valid text".to_string())?;
    src.execute("VACUUM INTO ?1", [tmp_str])
        .map_err(|e| format!("Couldn't copy the clip library: {e}"))?;
    undo.created_files.push(tmp.clone());
    let src_counts =
        table_counts(&src).map_err(|e| format!("Couldn't read the clip library: {e}"))?;
    drop(src);
    {
        let copy = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("Couldn't open the copied library: {e}"))?;
        let check: String = copy
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| format!("Couldn't check the copied library: {e}"))?;
        if check != "ok" {
            return Err(format!("The copied library failed its check: {check}"));
        }
        let copy_counts =
            table_counts(&copy).map_err(|e| format!("Couldn't read the copied library: {e}"))?;
        if copy_counts != src_counts {
            return Err("The copied library doesn't match the original".into());
        }
    }
    fs::rename(&tmp, to).map_err(|e| format!("Couldn't place the clip library: {e}"))?;
    undo.created_files.push(to.to_path_buf());
    Ok(())
}

/// What a failed move has to put back.
#[derive(Default)]
struct Undo {
    /// (now at, was at)
    renamed: Vec<(PathBuf, PathBuf)>,
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

impl Undo {
    fn run(&mut self) {
        for (now_at, was_at) in self.renamed.drain(..).rev() {
            let _ = fs::rename(&now_at, &was_at);
        }
        for f in self.created_files.drain(..).rev() {
            let _ = fs::remove_file(f);
        }
        for d in self.created_dirs.drain(..).rev() {
            // Only empty folders this move created.
            let _ = fs::remove_dir(d);
        }
    }
}

struct MoveLock(PathBuf);

impl MoveLock {
    fn acquire(home: &Path) -> Option<Self> {
        let path = home.join(LOCK_FILE);
        for _ in 0..2 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    let _ = f.write_all(std::process::id().to_string().as_bytes());
                    return Some(Self(path));
                }
                Err(_) => {
                    let stale = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > STALE_LOCK);
                    if !stale {
                        return None;
                    }
                    let _ = fs::remove_file(&path);
                }
            }
        }
        None
    }
}

impl Drop for MoveLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Removes what a move left in the old folder once 30 days have passed. Only the files the
/// move copied (and the old caches) go; anything else in that folder is left alone.
fn remove_old_copies_after_keep_period(old: &Path) {
    let Ok(stamp) = fs::read_to_string(old.join(MOVED_MARKER)) else {
        return;
    };
    let Ok(moved_at) = stamp.trim().parse::<u64>() else {
        return;
    };
    if now_secs().saturating_sub(moved_at) < KEEP_OLD_COPIES.as_secs() {
        return;
    }
    for f in [
        "config.json",
        "library.db",
        "library.db-wal",
        "library.db-shm",
    ] {
        let _ = fs::remove_file(old.join(f));
    }
    let _ = fs::remove_file(old.join("post_update_relaunch"));
    for d in [
        "ring_segments",
        "live_snapshots",
        "chimes",
        "previews",
        "whisper_work",
        "montage_work",
    ] {
        let p = old.join(d);
        if is_real_dir(&p) {
            let _ = fs::remove_dir_all(p);
        }
    }
    let _ = fs::remove_file(old.join(MOVED_MARKER));
    // Leaves the old folder itself only if nothing else is in it.
    let _ = fs::remove_dir(old);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn old_install(dir: &Path, clips: usize) {
        fs::create_dir_all(dir.join("models")).unwrap();
        fs::write(dir.join("models").join("ggml-tiny.en.bin"), b"model").unwrap();
        fs::create_dir_all(dir.join("previews").join("thumbs")).unwrap();
        fs::write(dir.join("previews").join("thumbs").join("a.webp"), b"still").unwrap();
        fs::create_dir_all(dir.join("ring_segments")).unwrap();
        fs::write(dir.join("ring_segments").join("seg_g1_1.mkv"), b"video").unwrap();
        fs::write(dir.join("config.json"), br#"{"schema_version":5}"#).unwrap();
        let conn = rusqlite::Connection::open(dir.join("library.db")).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE clips (id TEXT);")
            .unwrap();
        for i in 0..clips {
            conn.execute("INSERT INTO clips VALUES (?1)", [i.to_string()])
                .unwrap();
        }
    }

    #[test]
    fn moves_an_old_install_once_and_keeps_every_clip() {
        let root = tempdir().unwrap();
        let old = root.path().join("com.truong.TruongClips");
        let home = root.path().join("TruongClips");
        old_install(&old, 25);

        assert_eq!(resolve(&home, Some(&old)), Layout::legacy(&old));
        assert_eq!(move_between(&home, Some(&old)), MoveOutcome::Moved);
        let new = resolve(&home, Some(&old));
        assert_eq!(new, Layout::standard(&home));

        assert!(new.settings_file.is_file());
        assert!(new
            .data_dir
            .join("models")
            .join("ggml-tiny.en.bin")
            .is_file());
        assert!(new
            .cache_dir
            .join("previews")
            .join("thumbs")
            .join("a.webp")
            .is_file());
        let copied = rusqlite::Connection::open(new.db_path()).unwrap();
        let n: i64 = copied
            .query_row("SELECT count(*) FROM clips", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 25);
        // The old settings and library stay for 30 days; the old replay buffer is freed now.
        assert!(old.join("config.json").is_file());
        assert!(old.join("library.db").is_file());
        assert!(!old.join("ring_segments").exists());
        assert!(!home.join(LOCK_FILE).exists());

        // A second start does nothing.
        assert_eq!(move_between(&home, Some(&old)), MoveOutcome::NothingToMove);
    }

    #[test]
    fn a_failed_move_is_undone_and_the_old_folder_stays_in_use() {
        let root = tempdir().unwrap();
        let old = root.path().join("old");
        let home = root.path().join("TruongClips");
        old_install(&old, 3);
        // Something already sits where the models would go, so the move must stop.
        fs::create_dir_all(home.join("data").join("models")).unwrap();

        assert!(matches!(
            move_between(&home, Some(&old)),
            MoveOutcome::Failed(_)
        ));
        assert!(old.join("models").join("ggml-tiny.en.bin").is_file());
        assert!(old.join("previews").is_dir());
        assert!(!home.join("settings.json").exists());
        assert!(!home.join("data").join("library.db").exists());
        assert!(!home.join(DONE_MARKER).exists());
        assert_eq!(resolve(&home, Some(&old)), Layout::legacy(&old));
    }

    #[test]
    fn a_new_install_uses_the_new_folder_and_waits_for_a_busy_move() {
        let root = tempdir().unwrap();
        let home = root.path().join("TruongClips");
        assert_eq!(move_between(&home, None), MoveOutcome::NothingToMove);
        assert_eq!(resolve(&home, None), Layout::standard(&home));

        let other = root.path().join("Other");
        fs::create_dir_all(&other).unwrap();
        let held = MoveLock::acquire(&other).unwrap();
        assert!(MoveLock::acquire(&other).is_none());
        drop(held);
        assert!(MoveLock::acquire(&other).is_some());
    }

    #[test]
    fn old_copies_go_after_thirty_days() {
        let root = tempdir().unwrap();
        let old = root.path().join("old");
        old_install(&old, 1);
        fs::write(old.join("theme-keep.txt"), b"not ours").unwrap();
        let long_ago = now_secs() - KEEP_OLD_COPIES.as_secs() - 60;
        fs::write(old.join(MOVED_MARKER), long_ago.to_string()).unwrap();
        remove_old_copies_after_keep_period(&old);
        assert!(!old.join("config.json").exists());
        assert!(!old.join("library.db").exists());
        assert!(old.join("theme-keep.txt").is_file());
        assert!(old.join("models").is_dir());
    }
}
