// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }
    truongclips_lib::run();
}
