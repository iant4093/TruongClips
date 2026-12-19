//! Keeps the Settings › Theme choice in `settings.json`, so it survives updates, reinstalls
//! over the top and the Launcher's updates. The web view's own storage is only a fast copy for
//! the first paint. Older versions kept it in `theme.txt` in the app's config folder; that's
//! read once if `settings.json` has no theme yet.
//!
//! Register `theme::get_theme` and `theme::set_theme` in `generate_handler!`, add both names to
//! the app's command list in `build.rs`, allow both in the main window's capability and
//! `allow-get-theme` in every other window's (tray mini view, toasts).

use std::path::PathBuf;

use tauri::{AppHandle, Manager};
use truongclips_core::AppConfig;

use crate::state::AppState;

const OLD_FILE: &str = "theme.txt";

fn old_theme_file(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(OLD_FILE))
}

/// Theme ids are short lowercase words (`default`, `nord`, …); anything else is ignored.
fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_lowercase())
}

/// The saved theme id, or `None` when none was saved yet.
#[tauri::command]
pub fn get_theme(app: AppHandle) -> Option<String> {
    let st = app.try_state::<AppState>()?;
    let saved = {
        let _lock = st.config_lock().lock().ok()?;
        AppConfig::load_or_default(st.config_path())
            .ok()
            .and_then(|c| c.theme)
    };
    if let Some(id) = saved.filter(|id| valid(id)) {
        return Some(id);
    }
    let text = std::fs::read_to_string(old_theme_file(&app)?).ok()?;
    let id = text.trim();
    valid(id).then(|| id.to_string())
}

/// Saves the theme id in `settings.json` (written to a temporary file, then renamed).
#[tauri::command]
pub fn set_theme(app: AppHandle, id: String) -> Result<(), String> {
    if !valid(&id) {
        return Err("Unknown theme".into());
    }
    let st = app
        .try_state::<AppState>()
        .ok_or("TruongClips is still starting")?;
    let _lock = st
        .config_lock()
        .lock()
        .map_err(|_| "Config mutex poisoned".to_string())?;
    let mut cfg = AppConfig::load_or_default(st.config_path()).map_err(|e| e.to_string())?;
    if cfg.theme.as_deref() == Some(id.as_str()) {
        return Ok(());
    }
    cfg.theme = Some(id);
    cfg.save_atomic(st.config_path())
        .map_err(|e| e.to_string())?;
    if let Some(old) = old_theme_file(&app) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::valid;

    #[test]
    fn accepts_only_theme_ids() {
        assert!(valid("nord"));
        assert!(valid("default"));
        assert!(!valid(""));
        assert!(!valid("../x"));
        assert!(!valid("Nord"));
        assert!(!valid(&"a".repeat(33)));
    }
}
