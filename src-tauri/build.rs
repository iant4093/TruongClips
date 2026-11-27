fn main() {
    let app_manifest = tauri_build::AppManifest::new().commands(&[
        "check_update_feed",
        "install_native_update",
        "get_app_info",
        "get_daemon_status",
        "ping_daemon",
        "trigger_save_replay",
        "toggle_recording",
        "set_privacy_mode",
        "get_config",
        "update_config",
        "list_clips",
        "search_library",
    ]);

    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(app_manifest))
        .expect("failed to run tauri-build");
}
