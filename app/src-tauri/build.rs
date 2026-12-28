/// The app's commands. Listing them makes Tauri allow only those a capability grants.
const COMMANDS: &[&str] = &[
    "get_setup_state",
    "start_download",
    "run_self_test",
    "start_backend",
    "add_file",
    "list_jobs",
    "get_job",
    "page_image",
    "page_text",
    "save_page_edit",
    "remove_job",
    "open_output",
    "clear_finished",
    "resume_job",
    "get_settings",
    "set_settings",
    "count_unconverted",
    "set_watch_folder",
    "test_tablet",
    "set_tablet",
    "sync_tablet",
    "last_sync",
    "open_log",
    "check_update",
    "install_update",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("failed to run tauri-build");
}
