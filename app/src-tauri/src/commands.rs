//! The Tauri commands: each converts types and calls one [`App`] method. No logic here.
//! Their TypeScript wrappers are in `src/lib/api.ts`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::app::{App, AppError, SetupState};
use crate::jobs::{Job, JobError};
use crate::models::{Progress, Tier};
use crate::settings::{Backend, Settings};
use crate::tablet::{Found, Sync};
use crate::tray;
use crate::watch::Scan;

/// Sent with each model download's progress.
pub const DOWNLOAD_PROGRESS: &str = "download-progress";
/// Sent with a job's new state after every change.
pub const JOB_UPDATED: &str = "job-updated";
/// Sent with the app update's download progress.
pub const UPDATE_PROGRESS: &str = "update-progress";

/// Sent when a check of the watch folder added or removed jobs, or failed.
pub const WATCH_SCANNED: &str = "watch-scanned";
/// Sent when an unloaded model is started for new work, and when that has succeeded or failed.
pub const MODEL_STARTING: &str = "model-starting";
/// Sent with the result of each regular check of the tablet.
pub const TABLET_SYNCED: &str = "tablet-synced";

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
pub(crate) fn log(message: &str) {
    if let Some(path) = LOG_FILE.get()
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
    {
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        // One write, so it can't interleave with llama-server's output.
        let _ = file.write_all(format!("{time} error: {message}\n").as_bytes());
    }
}

/// The payload of [`WATCH_SCANNED`].
#[derive(Clone, Debug, Serialize)]
struct WatchScanned {
    changed: bool,
    problems: Vec<WatchProblem>,
}

#[derive(Clone, Debug, Serialize)]
struct WatchProblem {
    path: PathBuf,
    message: String,
}

/// Tells the UI about a scan of the watch folder, and logs its errors.
pub fn report_scan(handle: &AppHandle, scan: &Scan) {
    let problems = scan
        .errors
        .iter()
        .map(|(path, e)| {
            let message = e.to_string();
            log(&format!("watch folder: {message}"));
            WatchProblem {
                path: path.clone(),
                message,
            }
        })
        .collect();
    let changed = scan.changed;
    let _ = handle.emit(WATCH_SCANNED, WatchScanned { changed, problems });
}

/// Tells the UI about a check of the tablet, and logs its errors if they are new: a tablet that's
/// asleep gives the same one every time.
pub fn report_sync(handle: &AppHandle, sync: &Sync, new_errors: bool) {
    if new_errors {
        log_sync(sync);
    }
    let _ = handle.emit(TABLET_SYNCED, sync);
}

#[derive(Clone, Debug, Serialize)]
struct ModelStarting {
    starting: bool,
    error: Option<String>,
}

/// Tells the UI that an unloaded model is being started, or how that went.
pub fn report_start(handle: &AppHandle, start: Option<Result<(), AppError>>) {
    let starting = start.is_none();
    let error = start.and_then(|result| result.err()).map(|e| e.to_string());
    if let Some(message) = &error {
        log(message);
    }
    let _ = handle.emit(MODEL_STARTING, ModelStarting { starting, error });
}

fn log_sync(sync: &Sync) {
    for message in &sync.errors {
        log(&format!("tablet: {message}"));
    }
}

type Result<T, E = Error> = std::result::Result<T, E>;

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

/// The job as sent to the UI, which has no use for the fingerprints: 25 KB for a year of notes.
pub fn for_ui(job: Job) -> Job {
    Job {
        fingerprints: Vec::new(),
        ..job
    }
}

#[tauri::command]
pub async fn add_file(app: State<'_, App>, path: PathBuf) -> Result<Job> {
    Ok(for_ui(app.add_file(path)?))
}

#[tauri::command]
pub async fn list_jobs(app: State<'_, App>) -> Result<Vec<Job>> {
    Ok(app.list_jobs()?.into_iter().map(for_ui).collect())
}

#[tauri::command]
pub async fn get_job(app: State<'_, App>, id: String) -> Result<Job> {
    Ok(for_ui(app.get_job(&id)?))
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
    Ok(for_ui(app.save_page_edit(&id, index, &text, force)?))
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
pub async fn set_settings(
    handle: AppHandle,
    app: State<'_, App>,
    settings: Settings,
) -> Result<()> {
    let show_icon = |show| {
        tray::show_icon(&handle, show)
            .map_err(|e| Error::new(format!("could not show the icon: {e}"), false))
    };
    // Shown before saving and removed after, so that a hidden app always has its icon.
    let keep_running = settings.keep_running == Some(true);
    if keep_running {
        show_icon(true)?;
    }
    app.set_settings(settings).await?;
    if !keep_running {
        show_icon(false)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn count_unconverted(app: State<'_, App>, dir: PathBuf) -> Result<usize> {
    Ok(app.count_unconverted(&dir)?)
}

#[tauri::command]
pub async fn set_watch_folder(
    app: State<'_, App>,
    dir: Option<PathBuf>,
    convert_existing: bool,
) -> Result<()> {
    Ok(app.set_watch_folder(dir, convert_existing)?)
}

#[tauri::command]
pub async fn test_tablet(app: State<'_, App>, address: String) -> Result<Found> {
    Ok(app.test_tablet(&address).await?)
}

#[tauri::command]
pub async fn set_tablet(
    app: State<'_, App>,
    address: Option<String>,
    convert_existing: bool,
) -> Result<()> {
    Ok(app.set_tablet(address.as_deref(), convert_existing).await?)
}

#[tauri::command]
pub async fn sync_tablet(app: State<'_, App>) -> Result<Option<Sync>> {
    let sync = app.sync_tablet().await;
    sync.iter().for_each(log_sync);
    Ok(sync)
}

#[tauri::command]
pub async fn last_sync(app: State<'_, App>) -> Result<Option<Sync>> {
    Ok(app.last_sync())
}

#[tauri::command]
pub async fn open_log(handle: AppHandle, app: State<'_, App>) -> Result<()> {
    open(&handle, app.log_file()?)
}

// Updates

/// The update the last check found, so installing gets the version the user was shown.
#[derive(Default)]
pub struct PendingUpdate(Mutex<Option<Update>>);

/// A newer version of the app.
#[derive(Debug, Serialize)]
pub struct UpdateInfo {
    version: String,
    /// The release notes.
    notes: Option<String>,
}

/// Asks the release server for a newer version. `None` if this one is the newest, and always in
/// dev builds, which an update would overwrite with the release app.
#[tauri::command]
pub async fn check_update(
    handle: AppHandle,
    pending: State<'_, PendingUpdate>,
) -> Result<Option<UpdateInfo>> {
    if cfg!(debug_assertions) {
        return Ok(None);
    }
    let update = handle
        .updater()
        .map_err(update_error)?
        .check()
        .await
        .map_err(update_error)?;
    let info = update.as_ref().map(|u| UpdateInfo {
        version: u.version.clone(),
        notes: u.body.clone(),
    });
    *pending.0.lock().unwrap_or_else(|e| e.into_inner()) = update;
    Ok(info)
}

/// Downloads the update `check_update` found, checks its signature, installs it and restarts.
#[tauri::command]
pub async fn install_update(
    handle: AppHandle,
    app: State<'_, App>,
    pending: State<'_, PendingUpdate>,
) -> Result<()> {
    let update = pending
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| Error::new("there is no update to install".into(), false))?;
    // Checked before the download, which would be wasted.
    if std::env::current_exe().is_ok_and(|exe| runs_read_only(&exe)) {
        return Err(Error::new(
            "update failed: the app runs from a read-only location".into(),
            false,
        ));
    }
    let (mut done, mut last_percent) = (0, None);
    let bytes = update
        .download(
            |chunk, total| {
                done += chunk as u64;
                let total = total.unwrap_or(0);
                // An event per chunk would flood the UI, so send one per percent.
                let percent = (total > 0).then(|| done * 100 / total);
                if percent != last_percent {
                    last_percent = percent;
                    let _ = handle.emit(UPDATE_PROGRESS, Progress { done, total });
                }
            },
            || {},
        )
        .await
        .map_err(update_error)?;
    // As when quitting: unfinished jobs resume after the restart. On Windows the installer also
    // can't replace llama-server while it runs. If installing fails, the UI starts it again.
    // On Windows `install` starts the installer and exits; it starts the new version when done.
    app.with_backend_stopped(|| update.install(bytes))
        .await
        .map_err(update_error)?;
    handle.request_restart();
    Ok(())
}

/// macOS runs a downloaded app that wasn't moved with Finder from a read-only copy ("App
/// Translocation"). An app opened from its disk image fails later, with the same read-only error.
fn runs_read_only(exe: &Path) -> bool {
    exe.to_string_lossy().contains("/AppTranslocation/")
}

fn update_error(e: tauri_plugin_updater::Error) -> Error {
    Error::new(format!("update failed: {e}"), false)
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

    #[test]
    fn read_only_locations_are_detected() {
        for (exe, read_only) in [
            (
                "/Applications/Scriblume.app/Contents/MacOS/scriblume",
                false,
            ),
            (
                "/Users/me/Applications/Scriblume.app/Contents/MacOS/scriblume",
                false,
            ),
            (
                "/private/var/folders/28/x/T/AppTranslocation/F6EC/d/Scriblume.app/Contents/MacOS/scriblume",
                true,
            ),
            (
                "/Volumes/External/Scriblume.app/Contents/MacOS/scriblume",
                false,
            ),
        ] {
            assert_eq!(runs_read_only(Path::new(exe)), read_only, "{exe}");
        }
    }
}
