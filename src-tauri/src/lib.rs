mod commands;
mod ipc_client;
mod state;
mod updater;

use state::AppState;
use tauri::{WebviewUrl, WebviewWindowBuilder};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state = AppState::initialize().expect("failed to initialize TruongClips state");

    tauri::Builder::default()
        .manage(app_state)
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                .title("TruongClips")
                .inner_size(1200.0, 780.0)
                .min_inner_size(920.0, 620.0)
                .center();

            #[cfg(target_os = "windows")]
            {
                builder = builder.decorations(false).transparent(false);
            }

            #[cfg(target_os = "macos")]
            {
                builder = builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            builder.build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            updater::check_update_feed,
            updater::install_native_update,
            commands::get_app_info,
            commands::get_daemon_status,
            commands::ping_daemon,
            commands::trigger_save_replay,
            commands::toggle_recording,
            commands::set_privacy_mode,
            commands::get_config,
            commands::update_config,
            commands::list_clips,
            commands::search_library,
        ])
        .run(tauri::generate_context!())
        .expect("error while running TruongClips");
}
