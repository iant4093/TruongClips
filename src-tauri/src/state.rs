use crate::updater::{UpdateLockGuard, UpdaterAppState};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use truongclips_core::config::{
    default_cache_dir, default_config_path, default_data_dir, default_db_path, default_home_dir,
};
use truongclips_core::{default_ipc_endpoint, AppConfig, Database, GpuCapabilities};

fn probe_local_gpu_caps() -> GpuCapabilities {
    #[cfg(target_os = "windows")]
    {
        truongclips_platform_win::probe_gpu_capabilities()
    }
    #[cfg(target_os = "macos")]
    {
        truongclips_platform_mac::probe_gpu_capabilities()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        truongclips_platform_win::probe_gpu_capabilities()
    }
}

pub struct ResourceLockGuard {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for ResourceLockGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.key);
        }
    }
}

pub struct BgOpGuard {
    counter: Arc<Mutex<usize>>,
}

impl Drop for BgOpGuard {
    fn drop(&mut self) {
        if let Ok(mut count) = self.counter.lock() {
            *count = count.saturating_sub(1);
        }
    }
}

/// Each export owns its cancellation flag. A late Cancel click cannot stop a
/// subsequent export of the same clip, or affect any other background work.
#[derive(Default, Clone)]
pub struct ExportRequests(Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

pub struct ExportRequest {
    registry: ExportRequests,
    id: String,
    pub flag: Arc<AtomicBool>,
}

impl ExportRequests {
    pub fn register(&self, id: String) -> Result<ExportRequest, String> {
        let mut requests = self.0.lock().map_err(|_| "Export lock poisoned")?;
        if id.is_empty() || id.len() > 128 || requests.contains_key(&id) {
            return Err("Invalid or duplicate request.".into());
        }
        let flag = Arc::new(AtomicBool::new(false));
        requests.insert(id.clone(), Arc::clone(&flag));
        Ok(ExportRequest {
            registry: self.clone(),
            id,
            flag,
        })
    }

    pub fn cancel(&self, id: &str) -> bool {
        if let Ok(requests) = self.0.lock() {
            if let Some(flag) = requests.get(id) {
                flag.store(true, Ordering::Release);
                return true;
            }
        }
        false
    }

    pub fn busy(&self) -> bool {
        self.0
            .lock()
            .map(|requests| !requests.is_empty())
            .unwrap_or(true)
    }

    fn cancel_all(&self) {
        if let Ok(requests) = self.0.lock() {
            for flag in requests.values() {
                flag.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for ExportRequest {
    fn drop(&mut self) {
        if let Ok(mut requests) = self.registry.0.lock() {
            requests.remove(&self.id);
        }
    }
}

pub struct AppState {
    pub exports: ExportRequests,
    pub captions: ExportRequests,
    pub audio_previews: ExportRequests,
    pub playback: crate::playback::Sessions,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    home_dir: PathBuf,
    config_path: PathBuf,
    ipc_endpoint: String,
    gpu_caps: GpuCapabilities,
    db: Mutex<Database>,
    config_lock: Mutex<()>,
    autostart_lock: Mutex<()>,
    daemon_start_lock: tokio::sync::Mutex<()>,
    active_clip_ops: Arc<Mutex<HashSet<String>>>,
    active_model_downloads: Arc<Mutex<HashSet<String>>>,
    active_bg_ops: Arc<Mutex<usize>>,
    stem_sem: Arc<tokio::sync::Semaphore>,
    update_lock: Arc<AtomicBool>,
    quiescing: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
}

pub(crate) fn has_no_symlink_ancestors(path: &Path) -> bool {
    let mut current = PathBuf::new();
    for comp in path.components() {
        current.push(comp);
        if matches!(
            comp,
            std::path::Component::Prefix(_) | std::path::Component::RootDir
        ) {
            continue;
        }
        #[cfg(target_os = "macos")]
        {
            if current == Path::new("/tmp")
                || current == Path::new("/var")
                || current == Path::new("/etc")
            {
                continue;
            }
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

pub(crate) fn path_is_within_canonical(child: &Path, parent: &Path) -> bool {
    let strip_verbatim = |p: &Path| -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let s = p.to_string_lossy();
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let b = rest.as_bytes();
                if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                    return PathBuf::from(rest);
                }
            }
        }
        p.to_path_buf()
    };
    let norm = |p: &Path| -> Vec<String> {
        strip_verbatim(p)
            .components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().into_owned();
                if cfg!(target_os = "windows") {
                    s.to_ascii_lowercase()
                } else {
                    s
                }
            })
            .collect()
    };
    let c = norm(child);
    let p = norm(parent);
    !p.is_empty() && c.len() >= p.len() && c[..p.len()] == p[..]
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

// The exact job ID makes leftover exports identifiable without globbing a
// user's videos directory or deleting their existing destination.
pub(crate) fn export_temp_path(output: &Path, id: &str) -> PathBuf {
    let ext = output.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    output.with_file_name(format!(".truongclips-{id}.tmp.{ext}"))
}

fn cleanup_interrupted_export(output: &Path, id: &str) {
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        || !output.is_absolute()
        || truongclips_core::config::is_unc_or_network_path(output)
    {
        return;
    }
    let tmp = export_temp_path(output, id);
    if tmp != output
        && has_no_symlink_ancestors(&tmp)
        && fs::symlink_metadata(&tmp).is_ok_and(|m| m.is_file())
    {
        let _ = fs::remove_file(tmp);
    }
}

#[test]
fn cleanup_only_removes_the_recorded_jobs_temporary_file() {
    let root = std::env::temp_dir().join(format!("tc-export-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let out = root.join("original.mp4");
    let id = "ee457135-3c9d-4903-be8a-9c9fb3b650ae";
    let tmp = export_temp_path(&out, id);
    fs::write(&out, b"original").unwrap();
    fs::write(&tmp, b"temporary").unwrap();
    cleanup_interrupted_export(&out, "invalid");
    assert!(tmp.is_file());
    cleanup_interrupted_export(&out, id);
    assert!(!tmp.exists());
    assert_eq!(fs::read(&out).unwrap(), b"original");
    let _ = fs::remove_dir_all(root);
}

fn sweep_stale_temp_artifacts(data_dir: &Path) {
    if !has_no_symlink_ancestors(data_dir) || !is_real_dir(data_dir) {
        return;
    }
    for sub in ["whisper_work", "montage_work"] {
        let dir = data_dir.join(sub);
        if is_real_dir(&dir) {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    // Leftover export previews go, but the library's saved stills stay so they aren't all made
    // again on every launch.
    let previews = data_dir.join("previews");
    if is_real_dir(&previews) {
        if let Ok(entries) = fs::read_dir(&previews) {
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_name() == "thumbs" && is_real_dir(&path) {
                    continue;
                }
                if is_real_dir(&path) {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    // Sweep only stale (>60s) chime WAV files so we never race with an actively running daemon's afplay.
    let chimes_dir = data_dir.join("chimes");
    if is_real_dir(&chimes_dir) {
        if let Ok(entries) = fs::read_dir(&chimes_dir) {
            for entry in entries.flatten() {
                if !entry
                    .file_type()
                    .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
                {
                    continue;
                }
                let path = entry.path();
                let is_stale = fs::symlink_metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(60));
                if is_stale && path.extension().and_then(|e| e.to_str()) == Some("wav") {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    // Remove orphaned burn_*.srt files
    if let Ok(entries) = fs::read_dir(data_dir) {
        for entry in entries.flatten() {
            if !entry
                .file_type()
                .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
            {
                continue;
            }
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("burn_") && name.ends_with(".srt") {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    // Remove orphaned .part model downloads and interrupted .stage extraction directories
    let models_dir = data_dir.join("models");
    if is_real_dir(&models_dir) {
        if let Ok(entries) = fs::read_dir(&models_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("part") {
                    let _ = fs::remove_file(path);
                } else if ft.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("stage")
                {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
    }
    // Remove stale (>60s) orphaned live_snapshots temp files (*.tmp.*.mp4) so we never race with
    // an already-running daemon remuxing a live buffer snapshot.
    let snaps_dir = data_dir.join("live_snapshots");
    if is_real_dir(&snaps_dir) {
        if let Ok(entries) = fs::read_dir(&snaps_dir) {
            for entry in entries.flatten() {
                if !entry
                    .file_type()
                    .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
                {
                    continue;
                }
                let path = entry.path();
                let is_stale = fs::symlink_metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(60));
                if is_stale {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.contains(".tmp.") && name.ends_with(".mp4") {
                            let _ = fs::remove_file(path);
                        }
                    }
                }
            }
        }
    }
}

impl AppState {
    pub fn initialize() -> Result<Self, String> {
        let data_dir = default_data_dir();
        let cache_dir = default_cache_dir();
        let home_dir = default_home_dir();
        let _ = fs::create_dir_all(&cache_dir);
        let config_path = default_config_path();
        let db_path = default_db_path();
        let db = Database::open(&db_path).map_err(|err| {
            format!(
                "Failed to open library database at {}: {err}",
                db_path.display()
            )
        })?;

        let cfg = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let retention_days = i64::from(cfg.trash_retention_days.clamp(1, 365));

        // Crash-recovery housekeeping: mark interrupted export jobs as failed, purge expired trash
        // (unlinking expired files strictly inside TruongClips's own `output_dir`), and sweep stale temps.
        let now = chrono::Utc::now().timestamp();
        if let Ok(jobs) = db.list_export_jobs() {
            for job in jobs
                .iter()
                .filter(|job| matches!(job.status.as_str(), "running" | "queued" | "paused"))
            {
                cleanup_interrupted_export(Path::new(&job.output_path), &job.id);
            }
        }
        let _ = db.reset_stuck_export_jobs(now);
        let cutoff = now - retention_days * 86_400;
        if let (Ok(trashed), Ok(out)) = (db.list_trashed_clips(), fs::canonicalize(&cfg.output_dir))
        {
            if !truongclips_core::config::is_unc_or_network_path(&out) {
                for clip in trashed
                    .into_iter()
                    .filter(|c| c.deleted_at.is_some_and(|at| at <= cutoff))
                {
                    // Recheck in the same transaction as the unlink. A lock,
                    // detached drive or modified file leaves the row for retry.
                    let deleted =
                        db.permanently_delete_trashed_clip(&clip.id, |row, keep_camera| {
                            let p = Path::new(&row.file_path);
                            if row.deleted_at.is_none_or(|at| at > cutoff)
                                || !p.is_absolute()
                                || truongclips_core::config::is_unc_or_network_path(p)
                                || truongclips_core::config::has_windows_verbatim_or_device_prefix(
                                    p,
                                )
                                || truongclips_core::config::has_unsafe_windows_component(p)
                                || !has_no_symlink_ancestors(p)
                            {
                                return Err("Skipped unavailable clip.".into());
                            }
                            let folder = p
                                .parent()
                                .and_then(|dir| fs::canonicalize(dir).ok())
                                .ok_or("Folder unavailable.")?;
                            if !path_is_within_canonical(&folder, &out) && folder != out {
                                // External imports are only removed from the library.
                                if truongclips_core::facecam::FacecamTrack::from_health(
                                    &row.health_json,
                                )
                                .is_some()
                                {
                                    return Err(
                                        "Confirm deletion from this folder in Recently Deleted."
                                            .into(),
                                    );
                                }
                                return Ok(());
                            }
                            crate::commands::remove_clip_files(row, keep_camera)
                        });
                    if matches!(deleted, Ok(true)) {
                        crate::commands::remove_clip_thumbnails(&cache_dir, &clip.id);
                    }
                }
            }
        }
        sweep_stale_temp_artifacts(&data_dir);
        if cache_dir != data_dir {
            sweep_stale_temp_artifacts(&cache_dir);
        }
        let _ = crate::share_cache::maintain(
            &cache_dir,
            &HashSet::new(),
            crate::share_cache::Cleanup::Startup,
        );
        let gpu_caps = probe_local_gpu_caps();

        Ok(Self::from_storage(
            data_dir,
            cache_dir,
            home_dir,
            config_path,
            gpu_caps,
            db,
        ))
    }

    fn from_storage(
        data_dir: PathBuf,
        cache_dir: PathBuf,
        home_dir: PathBuf,
        config_path: PathBuf,
        gpu_caps: GpuCapabilities,
        db: Database,
    ) -> Self {
        Self {
            data_dir,
            cache_dir,
            home_dir,
            config_path,
            ipc_endpoint: default_ipc_endpoint(),
            gpu_caps,
            db: Mutex::new(db),
            config_lock: Mutex::new(()),
            autostart_lock: Mutex::new(()),
            daemon_start_lock: tokio::sync::Mutex::new(()),
            exports: ExportRequests::default(),
            captions: ExportRequests::default(),
            audio_previews: ExportRequests::default(),
            playback: crate::playback::Sessions::default(),
            active_clip_ops: Arc::new(Mutex::new(HashSet::new())),
            active_model_downloads: Arc::new(Mutex::new(HashSet::new())),
            active_bg_ops: Arc::new(Mutex::new(0)),
            // Only one editor owns the disk reader, even during rapid clip switches.
            stem_sem: Arc::new(tokio::sync::Semaphore::new(1)),
            update_lock: Arc::new(AtomicBool::new(false)),
            quiescing: Arc::new(AtomicBool::new(false)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Stills, audio previews, buffer snapshots: anything that can be rebuilt.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// TruongClips's own folder, holding settings, data, cache and logs.
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn ipc_endpoint(&self) -> &str {
        &self.ipc_endpoint
    }

    pub fn stem_sem(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(&self.stem_sem)
    }

    pub fn gpu_caps(&self) -> &GpuCapabilities {
        &self.gpu_caps
    }

    pub fn db(&self) -> &Mutex<Database> {
        &self.db
    }

    pub fn config_lock(&self) -> &Mutex<()> {
        &self.config_lock
    }

    pub fn autostart_lock(&self) -> &Mutex<()> {
        &self.autostart_lock
    }

    pub fn daemon_start_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.daemon_start_lock
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn is_quiescing_or_shutting_down(&self) -> bool {
        self.quiescing.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire)
    }

    pub fn try_lock_clip_op(&self, clip_id: &str) -> Result<ResourceLockGuard, String> {
        let mut set = self
            .active_clip_ops
            .lock()
            .map_err(|_| "Clip operation lock poisoned".to_string())?;
        if self.is_quiescing_or_shutting_down() {
            return Err("TruongClips is closing or updating. Try again after it restarts.".into());
        }
        if !set.insert(clip_id.to_string()) {
            return Err("This clip is busy. Try again when it finishes.".into());
        }
        Ok(ResourceLockGuard {
            set: Arc::clone(&self.active_clip_ops),
            key: clip_id.to_string(),
        })
    }

    pub fn try_lock_model_download(&self, model_id: &str) -> Result<ResourceLockGuard, String> {
        let mut set = self
            .active_model_downloads
            .lock()
            .map_err(|_| "Model download lock poisoned".to_string())?;
        if self.is_quiescing_or_shutting_down() {
            return Err("TruongClips is closing or updating. Try again after it restarts.".into());
        }
        if !set.insert(model_id.to_string()) {
            return Err(format!("{model_id} is already downloading."));
        }
        Ok(ResourceLockGuard {
            set: Arc::clone(&self.active_model_downloads),
            key: model_id.to_string(),
        })
    }
    /// True while an update is downloading or installing.
    pub fn is_updating(&self) -> bool {
        self.update_lock.load(Ordering::Acquire)
    }

    pub fn busy_reason(&self) -> Option<String> {
        let busy = |set: &Mutex<HashSet<String>>| set.lock().map(|s| !s.is_empty()).unwrap_or(true);
        if self.exports.busy() {
            return Some("A clip is being exported".into());
        }
        if self.captions.busy() {
            return Some("Captions are in progress".into());
        }
        if busy(&self.active_clip_ops) {
            return Some("A clip is being exported or edited".into());
        }
        if busy(&self.active_model_downloads) {
            return Some("A speech model is downloading".into());
        }
        if self.active_bg_ops.lock().map(|c| *c > 0).unwrap_or(true) {
            return Some("An import is running".into());
        }
        None
    }

    pub fn try_lock_bg_op(&self) -> Result<BgOpGuard, String> {
        let mut count = self
            .active_bg_ops
            .lock()
            .map_err(|_| "Background operation lock poisoned".to_string())?;
        if self.is_quiescing_or_shutting_down() {
            return Err("TruongClips is closing or updating. Try again after it restarts.".into());
        }
        *count += 1;
        Ok(BgOpGuard {
            counter: Arc::clone(&self.active_bg_ops),
        })
    }
}

impl UpdaterAppState for AppState {
    fn try_lock_update(&self) -> Option<UpdateLockGuard> {
        UpdateLockGuard::try_acquire(&self.update_lock)
    }

    fn enter_update_quiesce(&self) -> Result<UpdateLockGuard, String> {
        // Close admission first. Each writer checks this flag under its
        // registry lock or immediately after registering. Refusal drops the
        // guard without sending any cancellation signals.
        let guard = UpdateLockGuard::try_acquire(&self.quiescing)
            .ok_or("An update is already installing.")?;
        if self.is_shutting_down() {
            return Err("TruongClips is closing.".into());
        }
        if let Some(reason) = self.busy_reason() {
            return Err(format!("{reason}. Try again when it finishes."));
        }
        Ok(guard)
    }

    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.exports.cancel_all();
        self.captions.cancel_all();
        self.audio_previews.cancel_all();
    }

    fn cancel_all_and_wait(&self, timeout: std::time::Duration) -> bool {
        self.audio_previews.cancel_all();
        // Wait up to `timeout` for any in-flight clip exports/trims, model downloads, or
        // background sidecar/import ops to drain while `quiescing`/`shutting_down` prevents new starts.
        let deadline = std::time::Instant::now() + timeout;
        let mut drained = false;
        while std::time::Instant::now() < deadline {
            let busy_clips = self
                .active_clip_ops
                .lock()
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            let busy_models = self
                .active_model_downloads
                .lock()
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            let busy_bg = self.active_bg_ops.lock().map(|c| *c > 0).unwrap_or(false);
            if !busy_clips && !busy_models && !busy_bg {
                drained = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Ok(db) = self.db.lock() {
            let _ = db.wal_checkpoint_truncate();
        }
        drained
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

#[test]
fn update_refusal_preserves_work_and_closes_admission_only_while_installing() {
    let gpu = GpuCapabilities {
        adapter_name: "test".into(),
        available_backends: vec![],
        supported_codecs: vec![],
        software_fallback_only: true,
    };
    let app = AppState::from_storage(
        PathBuf::new(),
        PathBuf::new(),
        PathBuf::new(),
        PathBuf::new(),
        gpu,
        Database::open_in_memory().unwrap(),
    );
    let download = app.try_lock_update().unwrap();
    assert!(app.try_lock_update().is_none());
    // Work is allowed while the installer is still downloading.
    let preview = app.audio_previews.register("preview".into()).unwrap();
    for registry in [&app.exports, &app.captions] {
        let task = registry.register("active".into()).unwrap();
        assert!(app.enter_update_quiesce().is_err());
        assert!(!task.flag.load(Ordering::Acquire));
        assert!(!app.is_quiescing_or_shutting_down());
    }
    {
        let _clip = app.try_lock_clip_op("clip").unwrap();
        assert!(app.enter_update_quiesce().is_err());
    }
    {
        let _model = app.try_lock_model_download("model").unwrap();
        assert!(app.enter_update_quiesce().is_err());
    }
    {
        let _import = app.try_lock_bg_op().unwrap();
        assert!(app.enter_update_quiesce().is_err());
    }
    assert!(!preview.flag.load(Ordering::Acquire));
    assert!(!app.cancel_flag.load(Ordering::Acquire));
    let gate = app.enter_update_quiesce().unwrap();
    assert!(app.try_lock_clip_op("clip").is_err());
    assert!(app.try_lock_model_download("model").is_err());
    assert!(app.try_lock_bg_op().is_err());
    drop(gate);
    drop(download);
    assert!(app.try_lock_clip_op("clip").is_ok());
    assert!(!app.is_updating());
}

#[test]
fn export_cancellation_is_scoped_and_drops_on_return() {
    let requests = ExportRequests::default();
    let first = requests.register("one".into()).unwrap();
    let second = requests.register("two".into()).unwrap();
    assert!(requests.register("one".into()).is_err());
    assert!(requests.cancel("one"));
    assert!(first.flag.load(Ordering::Acquire));
    assert!(!second.flag.load(Ordering::Acquire));
    drop(first);
    assert!(!requests.cancel("one"));
    requests.cancel_all();
    assert!(second.flag.load(Ordering::Acquire));
}
