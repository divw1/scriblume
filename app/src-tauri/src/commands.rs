//! The Tauri commands: each converts types and calls one [`App`] method. No logic here.
//! Their TypeScript wrappers are in `src/lib/api.ts`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_opener::OpenerExt;

use crate::app::{App, AppError, SetupState};
use crate::jobs::{Job, JobError};
use crate::models::Tier;
use crate::settings::{Backend, Settings};

/// Sent with each model download's progress.
pub const DOWNLOAD_PROGRESS: &str = "download-progress";
/// Sent with a job's new state after every change.
pub const JOB_UPDATED: &str = "job-updated";

/// The log file, set at start-up. Command errors are added to it, since the UI shows only a
/// friendly version of them.
pub static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

/// What a failed command returns to the UI.
#[derive(Debug, Serialize)]
pub struct Error {
    message: String,
    /// The output file was changed outside the app; saving again with `force` overwrites it.
    conflict: bool,
}

impl From<AppError> for Error {
    fn from(e: AppError) -> Self {
        Error::new(
            e.to_string(),
            matches!(e, AppError::Job(JobError::Conflict(_))),
        )
    }
}

impl Error {
    /// Logs the error, unless it is a conflict, which is a question for the user.
    fn new(message: String, conflict: bool) -> Self {
        if !conflict {
            log(&message);
        }
        Self { message, conflict }
    }
}

/// Appends a timestamped line to the log file. A log that can't be written is skipped.
fn log(message: &str) {
    if let Some(path) = LOG_FILE.get()
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
    {
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        // One write, so it can't interleave with llama-server's output.
        let _ = file.write_all(format!("{time} error: {message}\n").as_bytes());
    }
}

type Result<T> = std::result::Result<T, Error>;

// Setup

#[tauri::command]
pub async fn get_setup_state(app: State<'_, App>) -> Result<SetupState> {
    Ok(app.setup_state().await)
}

#[tauri::command]
pub async fn start_download(handle: AppHandle, app: State<'_, App>, tier: Tier) -> Result<()> {
    Ok(app
        .download(tier, |progress| {
            let _ = handle.emit(DOWNLOAD_PROGRESS, progress);
        })
        .await?)
}

#[tauri::command]
pub async fn run_self_test(app: State<'_, App>, backend: Backend) -> Result<String> {
    Ok(app.self_test(backend).await?)
}

#[tauri::command]
pub async fn start_backend(app: State<'_, App>) -> Result<()> {
    Ok(app.start_backend().await?)
}

// Jobs

#[tauri::command]
pub async fn add_file(app: State<'_, App>, path: PathBuf) -> Result<Job> {
    Ok(app.add_file(path)?)
}

#[tauri::command]
pub async fn list_jobs(app: State<'_, App>) -> Result<Vec<Job>> {
    Ok(app.list_jobs()?)
}

#[tauri::command]
pub async fn get_job(app: State<'_, App>, id: String) -> Result<Job> {
    Ok(app.get_job(&id)?)
}

#[tauri::command]
pub async fn page_image(app: State<'_, App>, id: String, index: usize) -> Result<Option<PathBuf>> {
    Ok(app.page_image(&id, index)?)
}

#[tauri::command]
pub async fn page_text(app: State<'_, App>, id: String, index: usize) -> Result<Option<String>> {
    Ok(app.page_text(&id, index)?)
}

#[tauri::command]
pub async fn save_page_edit(
    app: State<'_, App>,
    id: String,
    index: usize,
    text: String,
    force: bool,
) -> Result<Job> {
    Ok(app.save_page_edit(&id, index, &text, force)?)
}

#[tauri::command]
pub async fn remove_job(app: State<'_, App>, id: String) -> Result<()> {
    Ok(app.remove_job(&id)?)
}

#[tauri::command]
pub async fn open_output(handle: AppHandle, app: State<'_, App>, id: String) -> Result<()> {
    open(&handle, &app.output_file(&id)?)
}

#[tauri::command]
pub async fn clear_finished(app: State<'_, App>) -> Result<()> {
    Ok(app.clear_finished()?)
}

#[tauri::command]
pub async fn resume_job(app: State<'_, App>, id: String) -> Result<()> {
    Ok(app.resume_job(&id)?)
}

// Settings

#[tauri::command]
pub async fn get_settings(app: State<'_, App>) -> Result<Settings> {
    Ok(app.settings())
}

#[tauri::command]
pub async fn set_settings(app: State<'_, App>, settings: Settings) -> Result<()> {
    Ok(app.set_settings(settings).await?)
}

#[tauri::command]
pub async fn open_log(handle: AppHandle, app: State<'_, App>) -> Result<()> {
    open(&handle, app.log_file()?)
}

/// Opens `path` in its default app.
fn open(handle: &AppHandle, path: &Path) -> Result<()> {
    handle
        .opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(|e| Error::new(e.to_string(), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_logged_but_conflicts_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        LOG_FILE.set(path.clone()).unwrap();

        let _ = Error::from(AppError::NotSetUp);
        let _ = Error::from(AppError::Job(JobError::Conflict("Notes.md".into())));
        let log = std::fs::read_to_string(path).unwrap();
        assert!(log.ends_with(" error: setup has not finished\n"), "{log}");
        assert_eq!(log.lines().count(), 1);
    }
}
