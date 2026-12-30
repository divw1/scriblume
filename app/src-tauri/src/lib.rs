pub mod app;
pub mod backend;
pub mod commands;
pub mod jobs;
pub mod models;
pub mod note;
pub mod pdf;
pub mod postprocess;
pub mod settings;
pub mod source;
pub mod tablet;
pub mod tray;
pub mod watch;

use std::sync::Arc;

use tauri::{Emitter, Manager, RunEvent, WindowEvent};

use crate::app::{App, Paths};
use crate::jobs::Job;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // Two copies would work on the same files. macOS allows only one by itself. Must come first.
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|handle, _, _| {
        tray::open_window(handle)
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|tauri_app| {
            let path = tauri_app.path();
            let paths = Paths {
                data_dir: path.app_data_dir()?,
                resource_dir: path.resource_dir()?,
                log_file: path.app_log_dir()?.join("app.log"),
            };
            let _ = commands::LOG_FILE.set(paths.log_file.clone());
            let handle = tauri_app.handle().clone();
            let notify = Arc::new(move |job: &Job| {
                let _ = handle.emit(commands::JOB_UPDATED, commands::for_ui(job.clone()));
            });
            tauri_app.manage(App::new(paths, backend::OLLAMA_URL, notify)?);
            tauri_app.manage(commands::PendingUpdate::default());
            let handle = tauri_app.handle().clone();
            std::thread::spawn(move || {
                let app = handle.state::<App>();
                app.watch(|scan| commands::report_scan(&handle, scan));
            });
            let handle = tauri_app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let app = handle.state::<App>();
                app.sync_regularly(|sync, new| commands::report_sync(&handle, sync, new))
                    .await;
            });
            let handle = tauri_app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let app = handle.state::<App>();
                app.unload_when_idle(|start| commands::report_start(&handle, start))
                    .await;
            });
            if tauri_app.state::<App>().settings().keep_running == Some(true)
                && let Err(e) = tray::show_icon(tauri_app.handle(), true)
            {
                commands::log(&format!("menu bar icon: {e}"));
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && !tray::closes(window)
            {
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_setup_state,
            commands::start_download,
            commands::run_self_test,
            commands::start_backend,
            commands::add_file,
            commands::list_jobs,
            commands::get_job,
            commands::page_image,
            commands::page_text,
            commands::save_page_edit,
            commands::remove_job,
            commands::open_output,
            commands::clear_finished,
            commands::resume_job,
            commands::get_settings,
            commands::set_settings,
            commands::count_unconverted,
            commands::set_watch_folder,
            commands::test_tablet,
            commands::set_tablet,
            commands::sync_tablet,
            commands::last_sync,
            commands::open_log,
            commands::check_update,
            commands::install_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|handle, event| match event {
            // Managed state isn't dropped on exit, so stop llama-server here.
            RunEvent::Exit => {
                if let Some(app) = handle.try_state::<App>() {
                    app.stop_backend();
                }
            }
            // A click on the Dock icon, or opening the app again.
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => tray::open_window(handle),
            _ => {}
        });
}
