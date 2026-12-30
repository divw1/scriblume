//! The app's state behind the Tauri commands: settings, the job store, and the engine (the
//! running OCR backend with its job worker). `commands.rs` only converts types and calls these.
//!
//! The engine starts once setup has finished: after a passing self-test, or on later launches
//! when the UI calls [`App::start_backend`]. Jobs can be added before that; the worker picks
//! them up when it starts.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::backend::{self, Api, BackendError, Detection, ManagedServer, ServerConfig};
use crate::jobs::{Job, JobError, JobStore, NewJob, Notify, Output, OutputDir, Previous, Worker};
use crate::models::{self, DownloadError, Progress, Recommendation, Tier};
use crate::postprocess::merge_lines;
use crate::settings::{Backend, Settings, SettingsError};
use crate::source::{Renderer, SourceError};
use crate::tablet::{Sync, TabletError};
use crate::watch::{Record, WatchError};

/// How long the model stays loaded without work. Longer than the time between two checks of the
/// tablet, so it isn't loaded again for every note while someone is writing.
const UNLOAD_AFTER: Duration = Duration::from_secs(10 * 60);

/// Where the app keeps its files.
pub struct Paths {
    /// `settings.json`, `jobs/`, `models/` and the server's PID file.
    pub data_dir: PathBuf,
    /// The bundled `llama/`, `pdfium/` and `sample.pdf`.
    pub resource_dir: PathBuf,
    /// The log Settings opens: llama-server's output and the app's errors.
    pub log_file: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("setup has not finished")]
    NotSetUp,
    #[error("the model is not running")]
    NotRunning,
    #[error("the {} model is not downloaded", .0.info().model)]
    NotDownloaded(Tier),
    #[error("the output file is not written yet")]
    NoOutput,
    #[error("the self-test read no text from the sample page")]
    NoText,
    #[error("could not access {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Job(#[from] JobError),
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error(transparent)]
    Tablet(#[from] TabletError),
}

pub(crate) type Result<T, E = AppError> = std::result::Result<T, E>;

/// What the setup wizard shows.
#[derive(Debug, Serialize)]
pub struct SetupState {
    /// The backend that passed its self-test, or `None` until setup has finished.
    pub backend: Option<Backend>,
    pub ollama: Detection,
    /// `None` if the machine's RAM can't be read.
    pub recommendation: Option<Recommendation>,
    pub tiers: Vec<TierState>,
}

#[derive(Debug, Serialize)]
pub struct TierState {
    pub tier: Tier,
    pub model: &'static str,
    /// Both files together.
    pub download_bytes: u64,
    pub min_ram_gb: u64,
    pub secs_per_page: u32,
    pub installed: bool,
}

/// The running backend and the worker using it. Fields drop in order: the worker stops before
/// the server.
struct Engine {
    backend: Backend,
    /// When a job last changed or was added.
    last_active: Arc<Mutex<Instant>>,
    worker: Worker,
    _server: Option<ManagedServer>,
}

/// Whether there is an engine.
enum EngineState {
    /// Not started yet, stopped, or being started.
    Stopped,
    /// Unloaded because there was no work. The next job starts it again.
    Unloaded,
    Running(Box<Engine>),
}

impl EngineState {
    fn running(&self) -> Option<&Engine> {
        match self {
            Self::Running(engine) => Some(engine),
            _ => None,
        }
    }
}

pub struct App {
    paths: Paths,
    ollama_url: String,
    settings: Mutex<Settings>,
    pub(crate) store: Arc<JobStore>,
    notify: Arc<Notify>,
    engine: Mutex<EngineState>,
    /// Wakes [`App::unload_when_idle`] to start an unloaded engine.
    work: tokio::sync::Notify,
    /// Held while a backend starts or the backend setting changes, so two starts can't run
    /// two servers and a start can't bring back a backend just switched away from.
    starting: tokio::sync::Mutex<()>,
    /// Held during a download, so two can't write the same files.
    downloading: tokio::sync::Mutex<()>,
    /// Which watched files were converted, and to what.
    pub(crate) watched: Arc<Record>,
    /// Wakes [`App::watch`] for a check right away.
    pub(crate) wake: mpsc::Sender<()>,
    pub(crate) woken: Mutex<mpsc::Receiver<()>>,
    /// Which notes on the tablet were seen, and where they were saved.
    pub(crate) tablet_record: PathBuf,
    /// Held while the tablet is checked, or the sync is turned on or off.
    pub(crate) syncing: tokio::sync::Mutex<()>,
    /// Wakes [`App::sync_regularly`] for a check right away.
    pub(crate) sync_wake: tokio::sync::Notify,
    pub(crate) last_sync: Mutex<Option<Sync>>,
}

impl App {
    /// Loads the settings. A settings file that can't be read is renamed to
    /// `settings.json.bad` and setup starts over, rather than the app refusing to start.
    /// `notify` gets every job change from the worker.
    pub fn new(paths: Paths, ollama_url: impl Into<String>, notify: Arc<Notify>) -> Result<Self> {
        for dir in [Some(paths.data_dir.as_path()), paths.log_file.parent()]
            .into_iter()
            .flatten()
        {
            fs::create_dir_all(dir).map_err(io_error(dir))?;
        }
        let settings = match Settings::load(&paths.data_dir) {
            Err(SettingsError::Parse { path, .. }) => {
                let bad = path.with_extension("json.bad");
                fs::rename(&path, &bad).map_err(io_error(&path))?;
                Settings::default()
            }
            loaded => loaded?,
        };
        let store = JobStore::new(paths.data_dir.join("jobs"));
        store.remove_incomplete();
        let watched = Record::new(&paths.data_dir);
        if let Ok(keep) = watched.jobs() {
            let _ = store.purge(&keep); // those that can't be deleted stay hidden
        }
        let (wake, woken) = mpsc::channel();
        Ok(Self {
            watched: Arc::new(watched),
            wake,
            woken: Mutex::new(woken),
            tablet_record: paths.data_dir.join("tablet.json"),
            syncing: tokio::sync::Mutex::new(()),
            sync_wake: tokio::sync::Notify::new(),
            last_sync: Mutex::new(None),
            settings: Mutex::new(settings),
            store: Arc::new(store),
            paths,
            ollama_url: ollama_url.into(),
            notify,
            engine: Mutex::new(EngineState::Stopped),
            work: tokio::sync::Notify::new(),
            starting: tokio::sync::Mutex::new(()),
            downloading: tokio::sync::Mutex::new(()),
        })
    }

    // Setup

    pub async fn setup_state(&self) -> SetupState {
        let models_dir = self.models_dir();
        SetupState {
            backend: self.settings().backend,
            ollama: backend::detect_ollama(&self.ollama_url).await,
            recommendation: models::total_ram().map(models::recommend),
            tiers: models::CATALOGUE
                .iter()
                .map(|info| TierState {
                    tier: info.tier,
                    model: info.model,
                    download_bytes: info.files.iter().map(|f| f.size).sum(),
                    min_ram_gb: info.min_ram_gb,
                    secs_per_page: info.secs_per_page,
                    installed: models::is_installed(info.tier, &models_dir),
                })
                .collect(),
        }
    }

    /// Downloads the tier's model. `progress` is called at most once per percent. A second call
    /// waits for the first, then finds the files in place.
    pub async fn download(&self, tier: Tier, mut progress: impl FnMut(Progress)) -> Result<()> {
        let _downloading = self.downloading.lock().await;
        let mut last_percent = None;
        models::download(tier, &self.models_dir(), |p| {
            let percent = p.done * 100 / p.total.max(1);
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                progress(p);
            }
        })
        .await?;
        Ok(())
    }

    /// Starts `backend` in place of the running one and reads the bundled sample page with it.
    /// If that gives text, the backend is saved as the one to use and starts working the queue.
    /// Returns the text read. On failure the saved backend, if any, is started again.
    pub async fn self_test(&self, backend: Backend) -> Result<String> {
        let _starting = self.starting.lock().await;
        // Stopped first: two models at once may not fit in memory.
        self.stop_backend();
        let result = self.try_backend(backend).await;
        if result.is_err()
            && let Some(saved) = self.settings().backend
        {
            // Its own error, if any, shows on the next `start_backend`.
            let _ = self.start_and_run(saved).await;
        }
        result
    }

    /// Starts the saved backend, unless it is running already.
    pub async fn start_backend(&self) -> Result<()> {
        let _starting = self.starting.lock().await;
        let backend = self.settings().backend.ok_or(AppError::NotSetUp)?;
        if self
            .engine()
            .running()
            .is_some_and(|e| e.backend == backend)
        {
            return Ok(());
        }
        self.start_and_run(backend).await
    }

    /// Stops the worker and the managed server, if running. Jobs resume on the next start.
    pub fn stop_backend(&self) {
        // Taken out first, so the server isn't stopped under the lock.
        let engine = std::mem::replace(&mut *self.engine(), EngineState::Stopped);
        drop(engine);
    }

    /// Like `stop_backend`, for when the app quits: also stops a server that is still starting,
    /// which nothing else would.
    pub fn shut_down(&self) {
        self.stop_backend();
        backend::stop_orphan(&self.pid_file(), &self.llama_dir());
    }

    /// Unloads the model once there has been no work for a while, as it takes up gigabytes of
    /// memory, and starts it again for the next job. If that fails, it tries again after the same
    /// time, or for the job after. Runs for as long as the app does. `report` is called when a start
    /// begins, with `None`, and with its result.
    pub async fn unload_when_idle(&self, report: impl Fn(Option<Result<()>>)) {
        self.unload_after(UNLOAD_AFTER, report).await
    }

    async fn unload_after(&self, idle: Duration, report: impl Fn(Option<Result<()>>)) {
        let mut failed_at: Option<Instant> = None;
        loop {
            let has_new_work = tokio::time::timeout(idle / 20, self.work.notified())
                .await
                .is_ok();
            let retry = failed_at.is_some_and(|at| at.elapsed() >= idle)
                && matches!(*self.engine(), EngineState::Unloaded)
                && self.has_work();
            if !has_new_work && !retry {
                self.unload_if_idle(idle).await;
                continue;
            }
            report(None);
            let started = self.start_backend().await;
            failed_at = started.is_err().then(Instant::now);
            report(Some(started));
        }
    }

    async fn unload_if_idle(&self, idle: Duration) {
        let _starting = self.starting.lock().await;
        let unloaded = {
            // Held while looking for jobs: one added meanwhile finds the engine unloaded.
            let mut engine = self.engine();
            let is_idle = engine
                .running()
                .is_some_and(|e| lock(&e.last_active).elapsed() >= idle);
            if !is_idle || self.has_work() {
                return;
            }
            std::mem::replace(&mut *engine, EngineState::Unloaded)
        };
        drop(unloaded); // not under the lock, as stopping the server takes a moment
    }

    /// Whether a job is being processed or waiting. If that can't be told, it counts as work.
    fn has_work(&self) -> bool {
        let is_open = |job: &Job| !job.is_finished() && job.paused.is_none();
        self.store
            .list()
            .map_or(true, |jobs| jobs.iter().any(is_open))
    }

    /// Stops the backend and keeps it from starting again until `install` returns, so an
    /// update's installer never finds llama-server running.
    pub async fn with_backend_stopped<T>(&self, install: impl FnOnce() -> T) -> T {
        let _starting = self.starting.lock().await;
        self.stop_backend();
        install()
    }

    /// The self-test: start, read the sample, then run and save the backend.
    async fn try_backend(&self, backend: Backend) -> Result<String> {
        let (server, ocr) = self.start(&backend).await?;

        let sample = self.paths.resource_dir.join("sample.pdf");
        let pdfium = self.pdfium_dir();
        let render_px = render_px(&backend);
        let png = tokio::task::spawn_blocking(move || {
            Renderer::new(pdfium)?.render(sample, 0, render_px)
        })
        .await
        .expect("rendering doesn't panic")?;
        let text = merge_lines(&ocr.ocr_page(&png).await?);
        if text.trim().is_empty() {
            return Err(AppError::NoText);
        }

        // Saved only once it runs, so setup can't count as finished with nothing running.
        self.run(backend.clone(), server, ocr)?;
        self.update_settings(|settings| settings.backend = Some(backend))?;
        Ok(text)
    }

    // Jobs

    /// Creates a job for a file with the current settings. It is processed once the backend
    /// runs.
    pub fn add_file(&self, source: PathBuf) -> Result<Job> {
        let job = self.create_and_record(source)?;
        self.enqueue(&job.id)?;
        Ok(job)
    }

    pub(crate) fn create_job(
        &self,
        source: PathBuf,
        created: Option<String>,
        previous: Previous,
    ) -> Result<Job> {
        let settings = self.settings();
        let output_dir = output_dir(&settings, &source, previous.output.as_ref());
        let backend = settings.backend.ok_or(AppError::NotSetUp)?;
        self.page_count(&source)?; // so that an error names this file and not the job's copy
        let new = NewJob {
            output_dir,
            source,
            format: settings.format,
            frontmatter: settings.frontmatter,
            model: model_name(&backend),
            render_px: render_px(&backend),
            created: created.unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string()),
            previous,
        };
        let renderer = Renderer::new(self.pdfium_dir())?;
        Ok(self.store.create(new, |file| renderer.fingerprints(file))?)
    }

    pub(crate) fn page_count(&self, source: &Path) -> Result<usize> {
        Ok(Renderer::new(self.pdfium_dir())?.page_count(source)?)
    }

    /// Queues a new job. Without an engine, the worker does so when it starts.
    pub(crate) fn enqueue(&self, id: &str) -> Result<()> {
        match &*self.engine() {
            EngineState::Running(engine) => {
                *lock(&engine.last_active) = Instant::now();
                engine.worker.resume(id)?;
            }
            EngineState::Unloaded => self.work.notify_one(),
            EngineState::Stopped => {}
        }
        Ok(())
    }

    pub fn list_jobs(&self) -> Result<Vec<Job>> {
        Ok(self.store.list()?)
    }

    pub fn get_job(&self, id: &str) -> Result<Job> {
        Ok(self.store.load(id)?)
    }

    /// The page image's path, or `None` until the page is rendered.
    pub fn page_image(&self, id: &str, index: usize) -> Result<Option<PathBuf>> {
        let path = self.store.page_image(id, index)?;
        Ok(path.exists().then_some(path))
    }

    pub fn page_text(&self, id: &str, index: usize) -> Result<Option<String>> {
        Ok(self.store.page_text(id, index)?)
    }

    pub fn save_page_edit(&self, id: &str, index: usize, text: &str, force: bool) -> Result<Job> {
        let replaced = matches!(self.store.load(id), Err(JobError::NotFound(_)));
        let job = self.store.save_page_edit(id, index, text, force)?;
        if replaced && !job.is_finished() {
            self.enqueue(id)?; // brought back, so its other pages are read too
        }
        Ok(job)
    }

    /// Removes the job and the text kept of its file, whatever that was called before. A new version
    /// is read from scratch.
    pub fn remove_job(&self, id: &str) -> Result<()> {
        let source = self.store.find(id).map(|job| job.source);
        self.store.remove(id)?;
        if let Ok(keep) = self.watched.jobs_except(id, source.as_deref()) {
            self.store.purge(&keep)?;
        }
        Ok(())
    }

    /// The job's output file, once written, so the UI can open it.
    pub fn output_file(&self, id: &str) -> Result<PathBuf> {
        let job = self.store.load(id)?;
        Ok(job.output.ok_or(AppError::NoOutput)?.path)
    }

    /// Empties the list of finished jobs. The text of each file's latest version is kept, for its
    /// next version to reuse.
    pub fn clear_finished(&self) -> Result<()> {
        self.store.hide_finished()?;
        // Without the record there is no telling which text is still needed.
        if let Ok(keep) = self.watched.jobs() {
            self.store.purge(&keep)?;
        }
        Ok(())
    }

    pub fn resume_job(&self, id: &str) -> Result<()> {
        if matches!(*self.engine(), EngineState::Stopped) {
            return Err(AppError::NotRunning);
        }
        self.enqueue(id)
    }

    // Settings

    pub fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    /// Saves the settings. Changing the backend stops the running one; start the new one with
    /// [`App::self_test`] or [`App::start_backend`]. The watch folder and
    /// the tablet stay as they are: only [`App::set_watch_folder`] and [`App::set_tablet`] change
    /// them, and `settings` may be older than their last change.
    pub async fn set_settings(&self, settings: Settings) -> Result<()> {
        let backend_changed = settings.backend != self.settings().backend;
        // Only then, as loading a model holds this for up to two minutes.
        let _starting = match backend_changed {
            true => Some(self.starting.lock().await),
            false => None,
        };
        self.update_settings(|current| {
            *current = Settings {
                backend: match backend_changed {
                    true => settings.backend,
                    false => current.backend.take(),
                },
                watch_dir: current.watch_dir.take(),
                notes_seen: current.notes_seen,
                tablet: current.tablet.take(),
                ..settings
            }
        })?;
        if backend_changed {
            self.stop_backend();
        }
        Ok(())
    }

    /// The log file, created if missing so it can be opened.
    pub fn log_file(&self) -> Result<&Path> {
        let path = &self.paths.log_file;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(io_error(path))?;
        Ok(path)
    }

    // Internals

    async fn start_and_run(&self, backend: Backend) -> Result<()> {
        let was_unloaded = matches!(*self.engine(), EngineState::Unloaded);
        self.stop_backend();
        let started = match self.start(&backend).await {
            Ok((server, ocr)) => self.run(backend, server, ocr),
            Err(e) => Err(e),
        };
        if started.is_err() && was_unloaded {
            *self.engine() = EngineState::Unloaded; // so that the next job tries again
        }
        started
    }

    async fn start(&self, backend: &Backend) -> Result<(Option<ManagedServer>, backend::Backend)> {
        match backend {
            Backend::Managed(tier) => {
                let models_dir = self.models_dir();
                if !models::is_installed(*tier, &models_dir) {
                    return Err(AppError::NotDownloaded(*tier));
                }
                let [model, mmproj] = &tier.info().files;
                let server = ManagedServer::start(&ServerConfig {
                    llama_dir: self.llama_dir(),
                    model: model.path(&models_dir),
                    mmproj: mmproj.path(&models_dir),
                    log_file: self.paths.log_file.clone(),
                    pid_file: self.pid_file(),
                })
                .await?;
                let ocr = server.backend().clone();
                Ok((Some(server), ocr))
            }
            Backend::Ollama { model } => Ok((
                None,
                backend::Backend::new(Api::Ollama, &self.ollama_url, model),
            )),
        }
    }

    /// Starts the worker on a started backend.
    fn run(
        &self,
        backend: Backend,
        server: Option<ManagedServer>,
        ocr: backend::Backend,
    ) -> Result<()> {
        let notify = self.notify.clone();
        let (watched, store) = (self.watched.clone(), self.store.clone());
        let last_active = Arc::new(Mutex::new(Instant::now()));
        let active = last_active.clone();
        // Under the lock, so a job added meanwhile is either listed by the new worker or sees
        // it and queues itself (twice is harmless: a finished job is skipped).
        let mut engine = self.engine();
        let worker = Worker::start(
            self.store.clone(),
            Renderer::new(self.pdfium_dir())?,
            Arc::new(ocr),
            Box::new(move |job| {
                *lock(&active) = Instant::now();
                if job.is_finished() {
                    // If this fails, the file's next version gets a new file: nothing is lost.
                    let _ = watched.finished(&store, job);
                }
                notify(job)
            }),
        )?;
        *engine = EngineState::Running(Box::new(Engine {
            backend,
            last_active,
            worker,
            _server: server,
        }));
        let _ = self.wake.send(());
        Ok(())
    }

    /// Changes the settings under their lock and saves them.
    pub(crate) fn update_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut current = lock(&self.settings);
        let mut settings = current.clone();
        change(&mut settings);
        settings.save(&self.paths.data_dir)?;
        *current = settings;
        Ok(())
    }

    fn engine(&self) -> MutexGuard<'_, EngineState> {
        lock(&self.engine)
    }

    fn models_dir(&self) -> PathBuf {
        self.paths.data_dir.join("models")
    }

    fn llama_dir(&self) -> PathBuf {
        self.paths.resource_dir.join("llama")
    }

    fn pid_file(&self) -> PathBuf {
        self.paths.data_dir.join("llama-server.pid")
    }

    fn pdfium_dir(&self) -> PathBuf {
        self.paths.resource_dir.join("pdfium")
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> AppError {
    let path = path.to_owned();
    move |source| AppError::Io { path, source }
}

/// Where the output of the file at `source` goes, or `None` for next to it. The output folder gets
/// the same subfolders as the watch folder. Files from elsewhere go straight into it, or stay with
/// their `earlier` output, which may date from when their folder was watched.
pub(crate) fn output_dir(
    settings: &Settings,
    source: &Path,
    earlier: Option<&Output>,
) -> Option<OutputDir> {
    let root = settings.output_dir.clone()?;
    let watch_dir = settings.watch_dir.as_deref();
    let dir = match watch_dir.and_then(|dir| source.strip_prefix(dir).ok()?.parent()) {
        Some(subfolder) if subfolder != Path::new("") => root.join(subfolder),
        Some(_) => root.clone(),
        None => earlier
            .and_then(|output| output.path.parent())
            .filter(|dir| dir.starts_with(&root))
            .unwrap_or(&root)
            .to_owned(),
    };
    Some(OutputDir { root, dir })
}

/// The model's name, for the output's frontmatter.
fn model_name(backend: &Backend) -> String {
    match backend {
        Backend::Managed(tier) => tier.info().model.to_owned(),
        Backend::Ollama { model } => model.clone(),
    }
}

/// Pages are rendered at the size the model was evaluated with. An Ollama model gets its
/// tier's size: GLM-OCR is the Light model.
fn render_px(backend: &Backend) -> u32 {
    let tier = match backend {
        Backend::Managed(tier) => *tier,
        Backend::Ollama { model } if model.starts_with("glm-ocr") => Tier::Light,
        Backend::Ollama { .. } => Tier::Standard,
    };
    tier.info().render_px
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;
    use tokio::sync::mpsc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::jobs::PageState;

    pub(crate) struct Env {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) app: App,
        updates: mpsc::UnboundedReceiver<Job>,
        pub(crate) ollama: MockServer,
    }

    impl Env {
        /// An app whose Ollama answers every page with `answer`.
        pub(crate) async fn new(answer: &str) -> Self {
            let ollama = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "message": { "content": answer } })),
                )
                .mount(&ollama)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources");
            fs::copy(resources.join("sample.pdf"), dir.path().join("Notes.pdf")).unwrap();
            let paths = Paths {
                data_dir: dir.path().join("data"),
                resource_dir: resources,
                log_file: dir.path().join("logs/llama-server.log"),
            };
            let (tx, updates) = mpsc::unbounded_channel();
            let notify = Arc::new(move |job: &Job| {
                let _ = tx.send(job.clone());
            });
            let app = App::new(paths, ollama.uri(), notify).unwrap();
            Self {
                dir,
                app,
                updates,
                ollama,
            }
        }

        fn pdf(&self) -> PathBuf {
            self.dir.path().join("Notes.pdf")
        }

        pub(crate) async fn finished(&mut self) -> Job {
            self.until(Job::is_finished).await
        }

        pub(crate) async fn paused(&mut self) -> Job {
            self.until(|job| job.paused.is_some()).await
        }

        async fn until(&mut self, reached: impl Fn(&Job) -> bool) -> Job {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let job = self.updates.recv().await.expect("worker stopped");
                    if reached(&job) {
                        return job;
                    }
                }
            })
            .await
            .expect("timed out waiting for the job")
        }
    }

    pub(crate) fn ollama() -> Backend {
        Backend::Ollama {
            model: "qwen3-vl:8b-instruct".into(),
        }
    }

    /// Runs `unload_after` with a short time beside `test`, and returns the starts it reported.
    async fn while_unloading(app: &App, test: impl Future<Output = ()>) -> Vec<Option<bool>> {
        let starts = Mutex::new(Vec::new());
        let report = |start: Option<Result<()>>| lock(&starts).push(start.map(|r| r.is_ok()));
        tokio::select! {
            () = app.unload_after(Duration::from_millis(200), report) => {}
            done = tokio::time::timeout(Duration::from_secs(30), test) => done.unwrap(),
        }
        starts.into_inner().unwrap()
    }

    async fn until_unloaded(app: &App) {
        let unloaded = async {
            while !matches!(*app.engine(), EngineState::Unloaded) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let limit = Duration::from_secs(30);
        tokio::time::timeout(limit, unloaded).await.unwrap();
    }

    #[tokio::test]
    async fn an_idle_model_is_unloaded_and_started_for_the_next_job() {
        let mut env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        let pdf = env.pdf();
        let (app, updates) = (&env.app, &mut env.updates);
        let starts = while_unloading(app, async {
            for _ in 0..2 {
                until_unloaded(app).await;
                app.add_file(pdf.clone()).unwrap();
                while !updates.recv().await.unwrap().is_finished() {}
            }
        })
        .await;
        assert_eq!(starts, [None, Some(true), None, Some(true)]);
    }

    #[tokio::test]
    async fn a_model_that_fails_to_start_is_tried_again() {
        let mut env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        let pdf = env.pdf();
        let (app, updates) = (&env.app, &mut env.updates);
        let use_backend = |backend| app.update_settings(|s| s.backend = Some(backend)).unwrap();
        let failures = AtomicUsize::new(0);
        let report = |start: Option<Result<()>>| {
            if let Some(Err(_)) = start {
                failures.fetch_add(1, Ordering::SeqCst);
                use_backend(ollama()); // works the next time
            }
        };
        let test = async {
            until_unloaded(app).await;
            use_backend(Backend::Managed(Tier::Light)); // not downloaded
            app.add_file(pdf).unwrap();
            while !updates.recv().await.unwrap().is_finished() {}
        };
        tokio::select! {
            () = app.unload_after(Duration::from_millis(200), report) => {}
            done = tokio::time::timeout(Duration::from_secs(30), test) => done.unwrap(),
        }
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_retry_by_hand_leaves_the_model_unloaded() {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        env.app.unload_if_idle(Duration::ZERO).await;
        let not_downloaded = Some(Backend::Managed(Tier::Light));
        env.app
            .update_settings(|settings| settings.backend = not_downloaded)
            .unwrap();
        env.app.start_backend().await.unwrap_err();
        assert!(matches!(*env.app.engine(), EngineState::Unloaded));
    }

    #[tokio::test]
    async fn settings_are_saved_while_a_model_starts() {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        let _starting = env.app.starting.lock().await;
        let settings = Settings {
            keep_running: Some(true),
            ..env.app.settings()
        };
        let saving = env.app.set_settings(settings.clone());
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, saving).await.unwrap().unwrap();
        assert_eq!(env.app.settings(), settings);
    }

    #[tokio::test]
    async fn a_model_with_work_or_that_never_ran_is_not_unloaded() {
        let env = Env::new("Text.").await;
        env.app.unload_if_idle(Duration::ZERO).await;
        assert!(matches!(*env.app.engine(), EngineState::Stopped));

        // A job the worker doesn't know about stays unfinished.
        env.app.self_test(ollama()).await.unwrap();
        let job = env.app.create_and_record(env.pdf()).unwrap();
        env.app.unload_if_idle(Duration::ZERO).await;
        assert!(env.app.engine().running().is_some());
        env.app.store.remove(&job.id).unwrap();
        env.app.unload_if_idle(Duration::from_secs(60)).await;
        assert!(env.app.engine().running().is_some(), "not idle for long");
        env.app.unload_if_idle(Duration::ZERO).await;
        assert!(matches!(*env.app.engine(), EngineState::Unloaded));
        env.app.stop_backend(); // as when quitting
        assert!(matches!(*env.app.engine(), EngineState::Stopped));
    }

    #[tokio::test]
    async fn a_passing_self_test_saves_the_backend_and_runs_jobs() {
        let mut env = Env::new("Sample text.").await;
        assert_eq!(env.app.self_test(ollama()).await.unwrap(), "Sample text.");
        assert_eq!(env.app.settings().backend, Some(ollama()));
        assert_eq!(
            Settings::load(&env.app.paths.data_dir).unwrap().backend,
            Some(ollama())
        );

        let job = env.app.add_file(env.pdf()).unwrap();
        assert_eq!(job.render_px, 2048);
        assert_eq!(job.model, "qwen3-vl:8b-instruct");
        let job = env.finished().await;
        assert!(job.pages.iter().all(|p| *p == PageState::Done));
        assert!(env.app.page_image(&job.id, 0).unwrap().is_some());
        assert_eq!(
            env.app.page_text(&job.id, 1).unwrap().as_deref(),
            Some("Sample text.")
        );
        assert_eq!(
            env.app.output_file(&job.id).unwrap(),
            env.dir.path().join("Notes.md")
        );
    }

    #[tokio::test]
    async fn the_backend_stays_stopped_while_an_update_installs() {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        env.app
            .with_backend_stopped(|| {
                assert!(env.app.engine().running().is_none());
                assert!(env.app.starting.try_lock().is_err(), "a start would wait");
            })
            .await;
    }

    #[tokio::test]
    async fn a_failing_self_test_saves_nothing() {
        let env = Env::new("   ").await;
        assert!(matches!(
            env.app.self_test(ollama()).await,
            Err(AppError::NoText)
        ));
        env.ollama.reset().await; // now answers 404, as for a missing model
        assert!(matches!(
            env.app.self_test(ollama()).await,
            Err(AppError::Backend(BackendError::Http { status: 404, .. }))
        ));
        assert_eq!(env.app.settings().backend, None);
        assert!(matches!(
            env.app.add_file(env.pdf()),
            Err(AppError::NotSetUp)
        ));
    }

    #[tokio::test]
    async fn jobs_added_before_the_backend_starts_run_once_it_does() {
        let mut env = Env::new("Text.").await;
        env.app
            .set_settings(Settings {
                backend: Some(ollama()),
                ..Settings::default()
            })
            .await
            .unwrap();
        let job = env.app.add_file(env.pdf()).unwrap();
        assert!(matches!(
            env.app.resume_job(&job.id),
            Err(AppError::NotRunning)
        ));
        assert!(matches!(
            env.app.output_file(&job.id),
            Err(AppError::NoOutput)
        ));

        env.app.start_backend().await.unwrap();
        assert_eq!(env.finished().await.id, job.id);
    }

    #[tokio::test]
    async fn changing_the_backend_stops_the_running_one() {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        let job = env.app.add_file(env.pdf()).unwrap();
        env.app.resume_job(&job.id).unwrap();

        let glm = Backend::Ollama {
            model: "glm-ocr".into(),
        };
        env.app
            .set_settings(Settings {
                backend: Some(glm),
                ..env.app.settings()
            })
            .await
            .unwrap();
        assert!(matches!(
            env.app.resume_job(&job.id),
            Err(AppError::NotRunning)
        ));
        assert_eq!(env.app.add_file(env.pdf()).unwrap().render_px, 1536);
    }

    #[tokio::test]
    async fn a_managed_backend_needs_its_model_downloaded() {
        let env = Env::new("Text.").await;
        assert!(matches!(
            env.app.start_backend().await,
            Err(AppError::NotSetUp)
        ));
        assert!(matches!(
            env.app.self_test(Backend::Managed(Tier::Light)).await,
            Err(AppError::NotDownloaded(Tier::Light))
        ));
        let state = env.app.setup_state().await;
        assert!(state.tiers.iter().all(|t| !t.installed));
        assert_eq!(state.backend, None);
    }

    #[tokio::test]
    async fn a_failed_self_test_restarts_the_saved_backend() {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        assert!(
            env.app
                .self_test(Backend::Managed(Tier::Light))
                .await
                .is_err()
        );
        let job = env.app.add_file(env.pdf()).unwrap();
        env.app.resume_job(&job.id).unwrap(); // running again
    }

    #[test]
    fn a_corrupt_settings_file_starts_setup_over() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), "{not json").unwrap();
        let paths = Paths {
            data_dir: dir.path().to_owned(),
            resource_dir: dir.path().to_owned(),
            log_file: dir.path().join("llama-server.log"),
        };
        let app = App::new(paths, "http://127.0.0.1:1", Arc::new(|_: &Job| {})).unwrap();
        assert_eq!(app.settings(), Settings::default());
        assert!(dir.path().join("settings.json.bad").exists());
    }

    #[tokio::test]
    async fn the_log_file_is_created_on_open() {
        let env = Env::new("Text.").await;
        let log = env.app.log_file().unwrap();
        assert!(log.exists());
    }
}
