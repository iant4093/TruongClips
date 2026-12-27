//! Keep a single physical input across replays, standalone recording,
//! mute, display switches and daemon restarts. The OS default is a
//! starting point and a fallback, never a reason to replace a working mic.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

// Stable endpoint UID, picker ID (Core Audio's picker uses the display name).
type Endpoint = (String, String);

#[derive(Default)]
struct Route {
    preference: Option<String>,
    current: Option<Endpoint>,
    file: PathBuf,
}

impl Route {
    fn load(dir: &Path, preference: Option<String>) -> Self {
        let file = dir.join("microphone.json");
        let current = std::fs::read(&file)
            .ok()
            .and_then(|data| serde_json::from_slice::<(Option<String>, Endpoint)>(&data).ok())
            .filter(|(key, (id, _))| *key == preference && !id.is_empty())
            .map(|(_, device)| device);
        Self {
            preference,
            current,
            file,
        }
    }

    fn target(&self) -> Option<&str> {
        self.current
            .as_ref()
            .map(|(uid, _)| uid.as_str())
            .or(self.preference.as_deref())
    }

    fn select(&mut self, preference: Option<String>) -> bool {
        if self.preference == preference {
            return false;
        }
        self.preference = preference;
        self.current = None;
        true
    }

    fn bind(&mut self, requested: Option<&str>, opened: &Endpoint) -> bool {
        // The other feed may have opened first, on a different default.
        // In that case reopen using its selection.
        if self.target() != requested && self.target() != Some(opened.0.as_str()) {
            return false;
        }
        self.current = Some(opened.clone());
        true
    }

    fn retry(&mut self, preference: &str) -> bool {
        // Only an explicit request for the saved input can move us off a
        // working fallback. Ignore stale clicks and unrelated settings.
        if self.preference.as_deref() != Some(preference)
            || self.current.as_ref().is_none_or(|(_, id)| id == preference)
        {
            return false;
        }
        self.current = None;
        true
    }

    fn persist(&self) -> std::io::Result<()> {
        use std::io::Write;
        if let (Some(parent), Some(current)) = (self.file.parent(), &self.current) {
            std::fs::create_dir_all(parent)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(&serde_json::to_vec(&(&self.preference, current))?)?;
            tmp.persist(&self.file).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

static ROUTE: std::sync::LazyLock<Mutex<Route>> = std::sync::LazyLock::new(Mutex::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn init_mic(dir: &Path, preference: Option<String>) {
    let route = Route::load(dir, preference);
    *ROUTE.lock().unwrap_or_else(|e| e.into_inner()) = route;
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

pub fn set_mic_device_id(preference: Option<String>) {
    let mut route = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
    if route.select(preference) {
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

pub fn retry_mic(preference: &str) {
    let mut route = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
    if route.retry(preference) {
        GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

pub(super) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub(super) fn target() -> Option<String> {
    ROUTE.lock().ok()?.target().map(str::to_owned)
}

pub fn active_mic_id() -> Option<String> {
    ROUTE
        .lock()
        .ok()?
        .current
        .as_ref()
        .map(|(_, name)| name.clone())
}

pub(super) fn accept(epoch: u64, requested: Option<&str>, opened: Option<Endpoint>) -> bool {
    let mut route = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
    if generation() != epoch {
        return false;
    }
    let Some(opened) = opened else { return true };
    if route.current.as_ref() == Some(&opened) {
        return true;
    }
    if !route.bind(requested, &opened) {
        return false;
    }
    // A tiny local file is written once per device change. Keep disk
    // access off the capture loop and avoid persisting an outdated open.
    drop(route);
    let _ = std::thread::Builder::new()
        .name("remember-mic".into())
        .spawn(move || {
            static FILE_WRITE: Mutex<()> = Mutex::new(());
            let _write = FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
            let route = {
                let current = ROUTE.lock().unwrap_or_else(|e| e.into_inner());
                if generation() != epoch || current.current.as_ref() != Some(&opened) {
                    return;
                }
                Route {
                    preference: current.preference.clone(),
                    current: current.current.clone(),
                    file: current.file.clone(),
                }
            };
            if let Err(e) = route.persist() {
                tracing::warn!("Could not remember microphone: {e}");
            }
        });
    true
}

#[test]
fn keep_input_across_default_changes_reopens_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let headset = ("uid-1".into(), "Headset".into());
    let webcam = ("uid-2".into(), "Webcam".into());
    let mut route = Route::load(dir.path(), None);
    assert!(route.bind(None, &headset));
    assert!(!route.bind(None, &webcam)); // concurrent recording opened after OS change
    assert!(!route.select(None)); // unrelated setting changed
    route.persist().unwrap();
    let mut route = Route::load(dir.path(), None);
    assert_eq!(route.target(), Some("uid-1"));
    // Only a failed lookup of the old endpoint permits a fallback.
    assert!(route.bind(Some("uid-1"), &webcam));
    assert_eq!(route.target(), Some("uid-2"));
    assert!(route.select(Some("Headset".into())));
    assert_eq!(route.target(), Some("Headset"));
    assert!(!route.bind(Some("uid-2"), &webcam));
    assert!(route.bind(Some("Headset"), &headset));
    assert!(!route.retry("Headset"));
    assert!(route.bind(Some("uid-1"), &webcam));
    route.persist().unwrap();
    let mut reloaded = Route::load(dir.path(), Some("Headset".into()));
    assert_eq!(reloaded.target(), Some("uid-2"));
    assert!(!reloaded.retry("Other"));
    assert!(!reloaded.select(Some("Headset".into())));
    assert!(reloaded.retry("Headset"));
    assert_eq!(reloaded.target(), Some("Headset"));
    assert_eq!(Route::load(dir.path(), None).target(), None);
    assert_eq!(
        Route::load(dir.path(), Some("Webcam".into())).target(),
        Some("Webcam")
    );
}
