use crate::updater::{UpdateLockGuard, UpdaterAppState};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use truongclips_core::config::{default_config_path, default_data_dir, default_db_path};
use truongclips_core::{default_ipc_endpoint, Database};

pub struct AppState {
    data_dir: PathBuf,
    config_path: PathBuf,
    ipc_endpoint: String,
    db: Mutex<Database>,
    update_lock: Arc<AtomicBool>,
    quiescing: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
}

impl AppState {
    pub fn initialize() -> Result<Self, String> {
        let data_dir = default_data_dir();
        let config_path = default_config_path();
        let db_path = default_db_path();
        let db = Database::open(&db_path).map_err(|err| {
            format!(
                "Failed to open library database at {}: {err}",
                db_path.display()
            )
        })?;

        Ok(Self {
            data_dir,
            config_path,
            ipc_endpoint: default_ipc_endpoint(),
            db: Mutex::new(db),
            update_lock: Arc::new(AtomicBool::new(false)),
            quiescing: Arc::new(AtomicBool::new(false)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn ipc_endpoint(&self) -> &str {
        &self.ipc_endpoint
    }

    pub fn db(&self) -> &Mutex<Database> {
        &self.db
    }
}

impl UpdaterAppState for AppState {
    fn try_lock_update(&self) -> Option<UpdateLockGuard> {
        UpdateLockGuard::try_acquire(&self.update_lock)
    }

    fn enter_update_quiesce(&self) -> UpdateLockGuard {
        UpdateLockGuard::set_scoped(&self.quiescing)
    }

    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    fn cancel_all_and_wait(&self, _timeout: std::time::Duration) {
        // Phase 6 export queue workers will join here cleanly before bundle replacement.
    }

    fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}
