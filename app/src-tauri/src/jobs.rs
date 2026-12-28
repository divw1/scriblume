//! The job queue: one job per file, kept on disk so nothing is lost on a quit or crash.
//!
//! Layout under the store's folder:
//! `<id>/job.json` (the [`Job`]), `<id>/pages/NNN.png` and `<id>/pages/NNN.md`, numbered from 001,
//! and until the job is finished `<id>/source.pdf` or `source.note`, a copy of the file: the
//! original may change or move meanwhile.
//! A single [`Worker`] processes jobs in order, one page at a time, because the GPU is the
//! bottleneck.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::backend::{Backend, BackendError};
use crate::models::hex;
use crate::postprocess::{Format, Meta, OutputOptions, PageText, assemble, merge_lines};
use crate::source::{FileType, Renderer, SourceError};

const JOB_FILE: &str = "job.json";

/// Turns a page image into text. [`Backend`] in the app, a fake in tests.
pub trait Ocr: Send + Sync {
    fn ocr_page<'a>(&'a self, png: &'a [u8]) -> BoxFuture<'a, Result<String, BackendError>>;
}

impl Ocr for Backend {
    fn ocr_page<'a>(&'a self, png: &'a [u8]) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(Backend::ocr_page(self, png))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageState {
    Pending,
    Done,
    Failed { reason: String },
}

/// The output file as this job last wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub path: PathBuf,
    /// SHA-256 of what was written, to notice changes made elsewhere (e.g. in Obsidian). Content
    /// rather than modification time, which some file systems keep only to the second.
    pub sha256: String,
}

/// What a new job needs, snapshotted so later settings changes don't affect it.
#[derive(Clone, Debug)]
pub struct NewJob {
    pub source: PathBuf,
    /// `None` writes the output next to the source file.
    pub output_dir: Option<PathBuf>,
    pub format: Format,
    pub frontmatter: bool,
    /// The model name, for the frontmatter.
    pub model: String,
    /// Page images' long edge in pixels.
    pub render_px: u32,
    /// `YYYY-MM-DD`, for the frontmatter.
    pub created: String,
    /// An earlier output of the same file, to be replaced unless it was changed since.
    pub replaces: Option<Output>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub source: PathBuf,
    pub output_dir: PathBuf,
    pub format: Format,
    pub frontmatter: bool,
    pub model: String,
    pub render_px: u32,
    pub created: String,
    /// See [`NewJob::replaces`]. Jobs saved by older versions don't have it.
    #[serde(default)]
    pub replaces: Option<Output>,
    /// The user has saved text for a page, so the job holds work that can't be redone. Jobs
    /// saved by older versions don't say, so they count as edited.
    #[serde(default = "yes")]
    pub edited: bool,
    /// A newer version of the file took this job's place. It is no longer listed or processed,
    /// but kept until [`JobStore::purge`], as the user may be editing it. Saving an edit brings
    /// it back.
    #[serde(default)]
    pub replaced: bool,
    /// One entry per page, in order.
    pub pages: Vec<PageState>,
    /// Why the job stopped before finishing, such as an unreachable backend. Resuming clears it.
    pub paused: Option<String>,
    /// Set once every page is done or failed and the output file is written.
    pub output: Option<Output>,
}

fn yes() -> bool {
    true
}

impl Job {
    pub fn is_finished(&self) -> bool {
        self.output.is_some()
    }

    /// When the job was created, in milliseconds since 1970: its id is that time.
    pub fn created_ms(&self) -> u64 {
        self.id
            .parse::<u128>()
            .unwrap_or_default()
            .div_euclid(1_000_000) as u64
    }

    pub fn has_failed_pages(&self) -> bool {
        let failed = |page: &PageState| matches!(page, PageState::Failed { .. });
        self.pages.iter().any(failed)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("no job {0}")]
    NotFound(String),
    #[error("job {id} has no page index {index}")]
    NoSuchPage { id: String, index: usize },
    #[error("could not access {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not a valid job: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{0} was changed outside the app")]
    Conflict(PathBuf),
    #[error(transparent)]
    Source(#[from] SourceError),
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> JobError {
    let path = path.to_owned();
    move |source| JobError::Io { path, source }
}

/// The jobs on disk. Changes to a job's state go through one lock, so the worker and the review
/// view can't overwrite each other's updates.
pub struct JobStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl JobStore {
    /// A store in `dir` (normally `<app data>/jobs`), created on first use.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn create(&self, new: NewJob, page_count: usize) -> Result<Job, JobError> {
        let _guard = self.lock();
        let output_dir = match new.output_dir {
            Some(dir) => dir,
            None => new.source.parent().unwrap_or(Path::new("")).to_owned(),
        };
        let id = self.new_job_dir()?;
        let job = Job {
            id,
            source: new.source,
            output_dir,
            format: new.format,
            frontmatter: new.frontmatter,
            model: new.model,
            render_px: new.render_px,
            created: new.created,
            replaces: new.replaces,
            edited: false,
            replaced: false,
            pages: vec![PageState::Pending; page_count],
            paused: None,
            output: None,
        };
        let pages = self.job_dir(&job.id).join("pages");
        let created = fs::create_dir(&pages)
            .map_err(io_error(&pages))
            .and_then(|()| {
                fs::copy(&job.source, self.source_copy(&job)).map_err(io_error(&job.source))
            })
            .and_then(|_| self.write(&job));
        if created.is_err() {
            let _ = fs::remove_dir_all(self.job_dir(&job.id));
        }
        created.map(|()| job)
    }

    pub fn load(&self, id: &str) -> Result<Job, JobError> {
        let _guard = self.lock();
        self.read_current(id)
    }

    /// All jobs but the replaced ones, oldest first. Folders without a readable job file, such as one left by a crash
    /// during `create`, are skipped.
    pub fn list(&self) -> Result<Vec<Job>, JobError> {
        let _guard = self.lock();
        let mut jobs = self.read_all()?;
        jobs.retain(|job| !job.replaced);
        Ok(jobs)
    }

    fn read_all(&self) -> Result<Vec<Job>, JobError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(&self.dir)(e)),
        };
        let mut ids: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        ids.sort();
        Ok(ids.iter().filter_map(|id| self.read(id).ok()).collect())
    }

    /// Deletes the job's folder. The output file stays.
    pub fn remove(&self, id: &str) -> Result<(), JobError> {
        let _guard = self.lock();
        let dir = self.job_dir(checked(id)?);
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => Err(JobError::NotFound(id.to_owned())),
            result => result.map_err(io_error(&dir)),
        }
    }

    /// Marks a job whose file has changed as replaced, unless it is finished or holds the user's
    /// edits. Returns the job if it was kept.
    pub fn discard(&self, id: &str) -> Result<Option<Job>, JobError> {
        let _guard = self.lock();
        let mut job = match self.read_current(id) {
            // A damaged job isn't listed either, and must not block its file.
            Err(JobError::NotFound(_) | JobError::Parse { .. }) => return Ok(None),
            job => job?,
        };
        if job.is_finished() || job.edited {
            return Ok(Some(job));
        }
        job.replaced = true;
        self.write(&job)?;
        Ok(None)
    }

    /// Points an unfinished job at its file's new place, and at the output to replace there.
    /// Returns whether there was such a job.
    pub fn relocate(
        &self,
        id: &str,
        source: &Path,
        replaces: Option<Output>,
    ) -> Result<bool, JobError> {
        let _guard = self.lock();
        let mut job = match self.read_current(id) {
            Err(JobError::NotFound(_) | JobError::Parse { .. }) => return Ok(false),
            job => job?,
        };
        if job.is_finished() {
            return Ok(false);
        }
        if job.source.parent() == Some(&job.output_dir) {
            job.output_dir = source.parent().unwrap_or(Path::new("")).to_owned();
        }
        job.source = source.to_owned();
        job.replaces = replaces;
        self.write(&job)?;
        Ok(true)
    }

    /// Deletes the replaced jobs. Only for when none can be open in the review view.
    pub fn purge(&self) -> Result<(), JobError> {
        let _guard = self.lock();
        for job in self.read_all()?.iter().filter(|job| job.replaced) {
            let dir = self.job_dir(&job.id);
            fs::remove_dir_all(&dir).map_err(io_error(&dir))?;
        }
        Ok(())
    }

    /// Removes every finished job.
    pub fn clear_finished(&self) -> Result<(), JobError> {
        self.purge()?;
        for job in self.list()?.iter().filter(|job| job.is_finished()) {
            self.remove(&job.id)?;
        }
        Ok(())
    }

    /// The page image at zero-based `index`, once rendered.
    pub fn page_image(&self, id: &str, index: usize) -> Result<PathBuf, JobError> {
        Ok(self.page_file(checked(id)?, index, "png"))
    }

    /// The page's text at zero-based `index`, or `None` if it has none yet.
    pub fn page_text(&self, id: &str, index: usize) -> Result<Option<String>, JobError> {
        let path = self.page_file(checked(id)?, index, "md");
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(&path)(e)),
        }
    }

    /// Saves the user's text for the page at zero-based `index` and, if the output file was
    /// written already, writes it again. If that file changed since the app wrote it, nothing is
    /// saved and the result is [`JobError::Conflict`], unless `force` is set. A replaced job is
    /// brought back, with a new output file.
    pub fn save_page_edit(
        &self,
        id: &str,
        index: usize,
        text: &str,
        force: bool,
    ) -> Result<Job, JobError> {
        let _guard = self.lock();
        let mut job = self.read(id)?;
        if index >= job.pages.len() {
            return Err(JobError::NoSuchPage {
                id: id.to_owned(),
                index,
            });
        }
        if let Some(output) = &job.output
            && !job.replaced
            && !force
            && !unchanged(output)
        {
            return Err(JobError::Conflict(output.path.clone()));
        }
        write_atomic(&self.page_file(id, index, "md"), text.as_bytes())?;
        job.pages[index] = PageState::Done;
        job.edited = true;
        if job.replaced {
            job.replaced = false;
            job.replaces = None;
            if job.is_finished() {
                let content = self.assemble(&job)?;
                self.write_new_file(&mut job, &content)?;
                return Ok(job);
            }
        }
        if let Some(path) = job.output.as_ref().map(|output| output.path.clone()) {
            let content = self.assemble(&job)?;
            write_atomic(&path, content.as_bytes())?;
            job.output = Some(Output {
                path,
                sha256: sha256(content.as_bytes()),
            });
        }
        self.write(&job)?;
        Ok(job)
    }

    /// Changes a job's state under the lock and saves it.
    fn update(&self, id: &str, change: impl FnOnce(&mut Job)) -> Result<Job, JobError> {
        let _guard = self.lock();
        let mut job = self.read_current(id)?;
        change(&mut job);
        self.write(&job)?;
        Ok(job)
    }

    /// Saves a rendered page image. Under the lock, so it can't race `remove`.
    fn save_image(&self, id: &str, index: usize, png: &[u8]) -> Result<(), JobError> {
        let _guard = self.lock();
        self.read_current(id)?; // the job still exists
        write_atomic(&self.page_file(id, index, "png"), png)
    }

    /// Records how a page went, saving its text. A page the user edited meanwhile keeps their
    /// text.
    fn record(&self, id: &str, index: usize, outcome: Outcome) -> Result<Job, JobError> {
        let _guard = self.lock();
        let mut job = self.read_current(id)?;
        if job.pages[index] != PageState::Pending {
            return Ok(job);
        }
        match outcome {
            Outcome::Text(text) => {
                write_atomic(&self.page_file(id, index, "md"), text.as_bytes())?;
                job.pages[index] = PageState::Done;
            }
            Outcome::Saved => job.pages[index] = PageState::Done,
            Outcome::Failed(reason) => job.pages[index] = PageState::Failed { reason },
            Outcome::Pause(reason) => job.paused = Some(reason),
        }
        self.write(&job)?;
        Ok(job)
    }

    /// Writes the output file for the first time: over the output this job replaces, if that is
    /// unchanged and every page was read, and otherwise to a new file.
    fn write_output(&self, id: &str) -> Result<Job, JobError> {
        let _guard = self.lock();
        let mut job = self.read_current(id)?;
        let content = self.assemble(&job)?;
        // Not if the output folder or format was changed since.
        let replaced = job.replaces.clone().filter(|old| {
            !job.has_failed_pages()
                && old.path.parent() == Some(&job.output_dir)
                && old.path.extension().is_some_and(|e| e == extension(&job))
        });
        let new = replaced.as_ref().map(|old| Output {
            path: old.path.clone(),
            sha256: sha256(content.as_bytes()),
        });
        // It holds the new content already if saving the job failed after an earlier write.
        if let (Some(old), Some(new)) = (replaced, new)
            && (unchanged(&old) || unchanged(&new))
        {
            write_atomic(&new.path, content.as_bytes())?;
            job.output = Some(new);
            self.write(&job)?;
            self.mark_replaced(&job);
        } else {
            self.write_new_file(&mut job, &content)?;
        }
        let _ = fs::remove_file(self.source_copy(&job)); // no longer needed
        Ok(job)
    }

    /// Writes the output to `<file name>.md` (or `.txt`), with `-1`, `-2`, … added if a file of
    /// that name exists already, and saves the job.
    fn write_new_file(&self, job: &mut Job, content: &str) -> Result<(), JobError> {
        let (stem, ext) = (file_stem(&job.source), extension(job));
        let (path, mut file) = (0..)
            .map(|n| match n {
                0 => job.output_dir.join(format!("{stem}.{ext}")),
                n => job.output_dir.join(format!("{stem}-{n}.{ext}")),
            })
            .find_map(
                |path| match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(io_error(&path)(e))),
                    Ok(file) => Some(Ok((path, file))),
                },
            )
            .expect("the name search only ends by finding a name")?;
        let written = file.write_all(content.as_bytes());
        drop(file);
        let saved = written.map_err(io_error(&path)).and_then(|()| {
            job.output = Some(Output {
                path: path.clone(),
                sha256: sha256(content.as_bytes()),
            });
            self.write(job)
        });
        if saved.is_err() {
            // Otherwise the retry would find the name taken and write `-1` beside it.
            let _ = fs::remove_file(&path);
        }
        saved
    }

    /// Marks the finished jobs whose output `job` replaced: saving an edit in one of those
    /// would bring back the old text. One that can't be marked only stays listed.
    fn mark_replaced(&self, job: &Job) {
        let path = |job: &Job| job.output.as_ref().map(|output| output.path.clone());
        for mut old in self.read_all().unwrap_or_default() {
            if old.id != job.id && old.is_finished() && path(&old) == path(job) {
                old.replaced = true;
                let _ = self.write(&old);
            }
        }
    }

    /// The output file's content, from the saved page texts.
    fn assemble(&self, job: &Job) -> Result<String, JobError> {
        let pages = (0..job.pages.len())
            .map(|index| {
                Ok(match self.page_text(&job.id, index)? {
                    Some(text) => PageText::Done(text),
                    None => PageText::Failed,
                })
            })
            .collect::<Result<Vec<_>, JobError>>()?;
        let opts = OutputOptions {
            format: job.format,
            frontmatter: job.frontmatter,
        };
        let meta = Meta {
            title: file_stem(&job.source),
            source: job
                .source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            created: job.created.clone(),
            ocr_method: job.model.clone(),
        };
        Ok(assemble(&pages, &opts, &meta))
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn job_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    fn page_file(&self, id: &str, index: usize, ext: &str) -> PathBuf {
        self.job_dir(id)
            .join("pages")
            .join(format!("{:03}.{ext}", index + 1))
    }

    /// The extension tells the renderer how to read it.
    fn source_copy(&self, job: &Job) -> PathBuf {
        let name = match FileType::of(&job.source) {
            Some(FileType::Note) => "source.note",
            _ => "source.pdf",
        };
        self.job_dir(&job.id).join(name)
    }

    /// Creates a new job folder named by the time, so names sort oldest first.
    fn new_job_dir(&self) -> Result<String, JobError> {
        fs::create_dir_all(&self.dir).map_err(io_error(&self.dir))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for n in now.. {
            let id = format!("{n:020}");
            let dir = self.job_dir(&id);
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(id),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_error(&dir)(e)),
            }
        }
        unreachable!("the time never runs out of numbers")
    }

    fn read(&self, id: &str) -> Result<Job, JobError> {
        let path = self.job_dir(checked(id)?).join(JOB_FILE);
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => JobError::NotFound(id.to_owned()),
            _ => io_error(&path)(e),
        })?;
        serde_json::from_slice(&bytes).map_err(|source| JobError::Parse { path, source })
    }

    /// Like `read`, but a replaced job counts as gone.
    fn read_current(&self, id: &str) -> Result<Job, JobError> {
        match self.read(id)? {
            job if job.replaced => Err(JobError::NotFound(id.to_owned())),
            job => Ok(job),
        }
    }

    fn write(&self, job: &Job) -> Result<(), JobError> {
        let json = serde_json::to_vec_pretty(job).expect("jobs always serialize");
        write_atomic(&self.job_dir(&job.id).join(JOB_FILE), &json)
    }
}

/// Rejects ids that aren't job folder names, so an id can't point outside the store.
fn checked(id: &str) -> Result<&str, JobError> {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(JobError::NotFound(id.to_owned()))
    }
}

/// Writes a temporary file and renames it, so a crash can't leave a half-written file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), JobError> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, bytes).map_err(io_error(path))?;
    fs::rename(&tmp, path).map_err(io_error(path))
}

/// Whether the output file is still as described.
pub(crate) fn unchanged(output: &Output) -> bool {
    fs::read(&output.path).is_ok_and(|bytes| sha256(&bytes) == output.sha256)
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The output file's extension.
fn extension(job: &Job) -> &'static str {
    match job.format {
        Format::Markdown => "md",
        Format::Text => "txt",
    }
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Processes queued jobs one page at a time in a background task. Dropping it stops the task,
/// at once, as quitting the app would; the next worker picks up where it stopped.
pub struct Worker {
    store: Arc<JobStore>,
    renderer: Arc<Renderer>,
    queue: mpsc::UnboundedSender<String>,
    task: JoinHandle<()>,
}

/// Sent the job's new state after every change: each page, a pause and the output file.
pub type Notify = dyn Fn(&Job) + Send + Sync;

impl Worker {
    /// Starts the worker and queues every unfinished job, paused ones included. Needs a Tokio
    /// runtime.
    pub fn start(
        store: Arc<JobStore>,
        renderer: Renderer,
        ocr: Arc<dyn Ocr>,
        notify: Box<Notify>,
    ) -> Result<Self, JobError> {
        let (queue, mut queued) = mpsc::unbounded_channel::<String>();
        let renderer = Arc::new(renderer);
        let run = Run {
            store: store.clone(),
            renderer: renderer.clone(),
            ocr,
            notify,
        };
        let task = tokio::spawn(async move {
            while let Some(id) = queued.recv().await {
                run.job(&id).await;
            }
        });
        let worker = Self {
            store,
            renderer,
            queue,
            task,
        };
        for job in worker.store.list()? {
            if !job.is_finished() {
                // A job that can't be saved stays listed, to be resumed or removed by hand.
                let _ = worker.resume(&job.id);
            }
        }
        Ok(worker)
    }

    /// Creates a job for a file and queues it.
    pub fn add(&self, new: NewJob) -> Result<Job, JobError> {
        let page_count = self.renderer.page_count(&new.source)?;
        let job = self.store.create(new, page_count)?;
        self.enqueue(&job.id);
        Ok(job)
    }

    /// Clears a job's pause and queues it again.
    pub fn resume(&self, id: &str) -> Result<(), JobError> {
        self.store.update(id, |job| job.paused = None)?;
        self.enqueue(id);
        Ok(())
    }

    fn enqueue(&self, id: &str) {
        // Fails only once the task has stopped, which happens only on drop.
        let _ = self.queue.send(id.to_owned());
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What the worker task owns.
struct Run {
    store: Arc<JobStore>,
    renderer: Arc<Renderer>,
    ocr: Arc<dyn Ocr>,
    notify: Box<Notify>,
}

/// How a page went.
enum Outcome {
    /// Fresh text from the model, after line merging.
    Text(String),
    /// The text was saved before a crash.
    Saved,
    Failed(String),
    /// The backend or source file can't be used: the page stays pending and the job pauses.
    Pause(String),
}

/// Errors that would fail every page, not just this one: the backend is down, the model is
/// missing (404) or still loading (503). Not retried.
fn pauses(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::Unreachable(_)
            | BackendError::Http {
                status: 404 | 503,
                ..
            }
    )
}

impl Run {
    async fn job(&self, id: &str) {
        if let Err(e) = self.pages(id).await {
            // Fails too if the job was removed meanwhile, which needs no notice.
            if let Ok(job) = self
                .store
                .update(id, |job| job.paused = Some(e.to_string()))
            {
                (self.notify)(&job);
            }
        }
    }

    /// Processes the job's pending pages in order, then writes the output file.
    async fn pages(&self, id: &str) -> Result<(), JobError> {
        loop {
            let job = self.store.load(id)?;
            if job.paused.is_some() || job.is_finished() {
                return Ok(());
            }
            let Some(index) = job.pages.iter().position(|p| *p == PageState::Pending) else {
                let job = self.store.write_output(id)?;
                (self.notify)(&job);
                return Ok(());
            };
            let outcome = self.page(&job, index).await?;
            let job = self.store.record(id, index, outcome)?;
            (self.notify)(&job);
        }
    }

    /// Render → OCR (retried once) → line merging → saved. Reuses an image or text saved before
    /// a crash.
    async fn page(&self, job: &Job, index: usize) -> Result<Outcome, JobError> {
        if self.store.page_file(&job.id, index, "md").exists() {
            return Ok(Outcome::Saved);
        }
        let png = match fs::read(self.store.page_file(&job.id, index, "png")) {
            Ok(png) => png,
            Err(_) => {
                let renderer = self.renderer.clone();
                let mut source = self.store.source_copy(job);
                if !source.exists() {
                    source = job.source.clone(); // a job from an older version
                }
                let px = job.render_px;
                let rendered =
                    tokio::task::spawn_blocking(move || renderer.render(source, index, px)).await;
                match rendered {
                    Ok(Ok(png)) => {
                        self.store.save_image(&job.id, index, &png)?;
                        png
                    }
                    // The file was moved, deleted or replaced: no page will render.
                    Ok(Err(e)) if e.affects_all_pages() => {
                        return Ok(Outcome::Pause(e.to_string()));
                    }
                    Ok(Err(e)) => return Ok(Outcome::Failed(e.to_string())),
                    Err(panic) => return Ok(Outcome::Failed(panic.to_string())),
                }
            }
        };
        let mut result = self.ocr.ocr_page(&png).await;
        if matches!(&result, Err(e) if !pauses(e)) {
            result = self.ocr.ocr_page(&png).await;
        }
        Ok(match result {
            Ok(raw) => Outcome::Text(merge_lines(&raw)),
            Err(e) if pauses(&e) => Outcome::Pause(e.to_string()),
            Err(e) => Outcome::Failed(e.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn resources() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("resources")
    }

    fn renderer() -> Renderer {
        Renderer::new(resources().join("pdfium")).expect("run scripts/fetch-deps.sh first")
    }

    /// Answers by call number (from 1): `Some` result, or `None` to never answer.
    type Script = dyn Fn(usize) -> Option<Result<String, BackendError>> + Send + Sync;

    struct FakeOcr {
        calls: AtomicUsize,
        script: Box<Script>,
    }

    impl FakeOcr {
        fn new(
            script: impl Fn(usize) -> Option<Result<String, BackendError>> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                script: Box::new(script),
            })
        }

        /// Answers "Text N." on call N.
        fn ok() -> Arc<Self> {
            Self::new(|n| Some(Ok(format!("Text {n}."))))
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Ocr for FakeOcr {
        fn ocr_page<'a>(&'a self, _png: &'a [u8]) -> BoxFuture<'a, Result<String, BackendError>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let answer = (self.script)(n);
            Box::pin(async move {
                match answer {
                    Some(result) => result,
                    None => std::future::pending().await,
                }
            })
        }
    }

    /// A temporary app folder with a copy of the two-page sample PDF.
    struct Env {
        dir: tempfile::TempDir,
        store: Arc<JobStore>,
    }

    impl Env {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::copy(resources().join("sample.pdf"), dir.path().join("Notes.pdf")).unwrap();
            let store = Arc::new(JobStore::new(dir.path().join("jobs")));
            Self { dir, store }
        }

        fn new_job(&self) -> NewJob {
            NewJob {
                source: self.dir.path().join("Notes.pdf"),
                output_dir: None,
                format: Format::Markdown,
                frontmatter: false,
                model: "fake".into(),
                render_px: 256,
                created: "2026-12-20".into(),
                replaces: None,
            }
        }

        fn output(&self) -> PathBuf {
            self.dir.path().join("Notes.md")
        }

        /// Starts a worker whose updates arrive on the returned channel.
        fn worker(&self, ocr: Arc<FakeOcr>) -> (Worker, mpsc::UnboundedReceiver<Job>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let notify = Box::new(move |job: &Job| {
                let _ = tx.send(job.clone());
            });
            let worker = Worker::start(self.store.clone(), renderer(), ocr, notify).unwrap();
            (worker, rx)
        }

        /// Adds the sample and waits until its job is finished.
        async fn finished_job(&self) -> Job {
            let (worker, mut updates) = self.worker(FakeOcr::ok());
            worker.add(self.new_job()).unwrap();
            until(&mut updates, Job::is_finished).await
        }
    }

    /// Waits for the first update that matches.
    async fn until(updates: &mut mpsc::UnboundedReceiver<Job>, done: impl Fn(&Job) -> bool) -> Job {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let job = updates.recv().await.expect("worker stopped");
                if done(&job) {
                    return job;
                }
            }
        })
        .await
        .expect("timed out waiting for the job")
    }

    const BOTH_PAGES: &str = "## Page 1\n\nText 1.\n\n## Page 2\n\nText 2.";

    #[tokio::test]
    async fn all_pages_succeed_and_the_output_is_written() {
        let env = Env::new();
        let ocr = FakeOcr::ok();
        let (worker, mut updates) = env.worker(ocr.clone());
        let job = worker.add(env.new_job()).unwrap();
        assert_eq!(job.pages, vec![PageState::Pending; 2]);
        assert_eq!(job.output_dir, env.dir.path());

        let first = until(&mut updates, |_| true).await;
        assert_eq!(first.pages, [PageState::Done, PageState::Pending]);
        let job = until(&mut updates, Job::is_finished).await;

        assert_eq!(ocr.calls(), 2);
        assert_eq!(job.pages, vec![PageState::Done; 2]);
        let output = job.output.as_ref().unwrap();
        assert_eq!(output.path, env.output());
        let content = fs::read_to_string(env.output()).unwrap();
        assert_eq!(content, BOTH_PAGES);
        assert_eq!(output.sha256, sha256(content.as_bytes()));
        assert_eq!(env.store.load(&job.id).unwrap(), job);
        assert!(env.store.page_image(&job.id, 1).unwrap().is_file());
        assert_eq!(
            env.store.page_text(&job.id, 0).unwrap().as_deref(),
            Some("Text 1.")
        );
    }

    #[tokio::test]
    async fn raw_text_goes_through_line_merging() {
        let env = Env::new();
        let (worker, mut updates) = env.worker(FakeOcr::new(|_| Some(Ok("one\ntwo.".into()))));
        let job = worker.add(env.new_job()).unwrap();
        until(&mut updates, Job::is_finished).await;
        assert_eq!(
            env.store.page_text(&job.id, 0).unwrap().as_deref(),
            Some("one two.")
        );
    }

    #[tokio::test]
    async fn a_page_that_fails_once_is_retried() {
        let env = Env::new();
        let ocr = FakeOcr::new(|n| {
            Some(match n {
                1 => Err(BackendError::BadResponse("garbled".into())),
                n => Ok(format!("Text {}.", n - 1)),
            })
        });
        let (worker, mut updates) = env.worker(ocr.clone());
        worker.add(env.new_job()).unwrap();
        let job = until(&mut updates, Job::is_finished).await;
        assert_eq!(ocr.calls(), 3);
        assert_eq!(job.pages, vec![PageState::Done; 2]);
        assert_eq!(fs::read_to_string(env.output()).unwrap(), BOTH_PAGES);
    }

    #[tokio::test]
    async fn a_page_that_fails_twice_gets_the_failure_marker() {
        let env = Env::new();
        let ocr = FakeOcr::new(|n| {
            Some(match n {
                1 | 2 => Err(BackendError::Http {
                    status: 500,
                    body: "boom".into(),
                }),
                _ => Ok("Second.".into()),
            })
        });
        let (worker, mut updates) = env.worker(ocr.clone());
        let job = worker.add(env.new_job()).unwrap();
        let job_done = until(&mut updates, Job::is_finished).await;

        assert_eq!(ocr.calls(), 3);
        assert!(
            matches!(&job_done.pages[0], PageState::Failed { reason } if reason.contains("boom")),
            "{:?}",
            job_done.pages
        );
        assert_eq!(job_done.pages[1], PageState::Done);
        assert_eq!(env.store.page_text(&job.id, 0).unwrap(), None);
        assert_eq!(
            fs::read_to_string(env.output()).unwrap(),
            "## Page 1\n\n<!-- page 1: OCR failed -->\n\n## Page 2\n\nSecond."
        );
    }

    #[tokio::test]
    async fn an_unreachable_backend_pauses_the_job_until_resumed() {
        let env = Env::new();
        let ocr = FakeOcr::new(|n| {
            Some(match n {
                2 => Err(BackendError::Unreachable("http://127.0.0.1:1".into())),
                n => Ok(format!("Text {}.", n.min(2))),
            })
        });
        let (worker, mut updates) = env.worker(ocr.clone());
        let job = worker.add(env.new_job()).unwrap();

        let paused = until(&mut updates, |job| job.paused.is_some()).await;
        assert_eq!(ocr.calls(), 2, "unreachable is not retried");
        assert_eq!(paused.pages, [PageState::Done, PageState::Pending]);
        assert!(!env.output().exists());

        worker.resume(&job.id).unwrap();
        let finished = until(&mut updates, Job::is_finished).await;
        assert_eq!(finished.paused, None);
        assert_eq!(fs::read_to_string(env.output()).unwrap(), BOTH_PAGES);
    }

    #[tokio::test]
    async fn a_missing_model_pauses_without_retry() {
        let env = Env::new();
        let ocr = FakeOcr::new(|_| {
            Some(Err(BackendError::Http {
                status: 404,
                body: "model not found".into(),
            }))
        });
        let (worker, mut updates) = env.worker(ocr.clone());
        worker.add(env.new_job()).unwrap();
        let paused = until(&mut updates, |job| job.paused.is_some()).await;
        assert_eq!(ocr.calls(), 1);
        assert_eq!(paused.pages, vec![PageState::Pending; 2]);
    }

    #[tokio::test]
    async fn a_job_reads_the_pdf_as_it_was_when_added() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 2).unwrap();
        fs::write(&job.source, "something else").unwrap();
        let (_worker, mut updates) = env.worker(FakeOcr::ok());

        let finished = until(&mut updates, Job::is_finished).await;
        assert_eq!(finished.pages, vec![PageState::Done; 2]);
        assert!(!env.store.source_copy(&job).exists());
    }

    #[tokio::test]
    async fn a_missing_source_pdf_pauses_a_job_without_a_copy() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 2).unwrap();
        fs::remove_file(&job.source).unwrap();
        fs::remove_file(env.store.source_copy(&job)).unwrap();
        let ocr = FakeOcr::ok();
        let (_worker, mut updates) = env.worker(ocr.clone());
        let paused = until(&mut updates, |job| job.paused.is_some()).await;
        assert!(paused.paused.unwrap().contains("Notes.pdf"));
        assert_eq!(paused.pages, vec![PageState::Pending; 2]);
        assert_eq!(ocr.calls(), 0);
    }

    #[tokio::test]
    async fn a_job_that_cannot_be_saved_does_not_stop_the_others() {
        let env = Env::new();
        let stuck = env.store.create(env.new_job(), 2).unwrap();
        // A folder where the temporary job file goes makes every save of this job fail.
        fs::create_dir(env.store.job_dir(&stuck.id).join("job.json.tmp")).unwrap();
        let (worker, mut updates) = env.worker(FakeOcr::ok());
        let job = worker.add(env.new_job()).unwrap();
        let done = until(&mut updates, Job::is_finished).await;
        assert_eq!(done.id, job.id);
    }

    #[tokio::test]
    async fn stopping_mid_job_resumes_at_the_first_page_without_text() {
        let env = Env::new();
        // The first worker finishes page 1, then stops while page 2 is being read.
        let (worker, mut updates) =
            env.worker(FakeOcr::new(|n| (n == 1).then(|| Ok("Text 1.".into()))));
        let job = worker.add(env.new_job()).unwrap();
        until(&mut updates, |job| job.pages[0] == PageState::Done).await;
        drop(worker);
        assert_eq!(
            env.store.load(&job.id).unwrap().pages,
            [PageState::Done, PageState::Pending]
        );

        let ocr = FakeOcr::new(|_| Some(Ok("Text 2.".into())));
        let (_worker, mut updates) = env.worker(ocr.clone());
        until(&mut updates, Job::is_finished).await;
        assert_eq!(ocr.calls(), 1);
        assert_eq!(fs::read_to_string(env.output()).unwrap(), BOTH_PAGES);
    }

    #[tokio::test]
    async fn text_saved_before_a_crash_is_not_read_again() {
        // A crash between saving a page's text and updating job.json.
        let env = Env::new();
        let job = env.store.create(env.new_job(), 2).unwrap();
        fs::write(env.store.page_file(&job.id, 0, "md"), "Text 1.").unwrap();

        let ocr = FakeOcr::new(|_| Some(Ok("Text 2.".into())));
        let (_worker, mut updates) = env.worker(ocr.clone());
        until(&mut updates, Job::is_finished).await;
        assert_eq!(ocr.calls(), 1);
        assert_eq!(fs::read_to_string(env.output()).unwrap(), BOTH_PAGES);
    }

    #[tokio::test]
    async fn an_existing_output_file_is_not_overwritten() {
        let env = Env::new();
        fs::write(env.output(), "mine").unwrap();
        fs::write(env.dir.path().join("Notes-1.md"), "mine too").unwrap();
        let job = env.finished_job().await;
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "mine");
        let path = env.dir.path().join("Notes-2.md");
        assert_eq!(job.output.unwrap().path, path);
        assert_eq!(fs::read_to_string(path).unwrap(), BOTH_PAGES);
    }

    #[test]
    fn an_unchanged_earlier_output_is_replaced() {
        let env = Env::new();
        let write = |text: &str, replaces: Option<Output>| {
            let new = NewJob {
                replaces,
                ..env.new_job()
            };
            let job = env.store.create(new, 1).unwrap();
            fs::write(env.store.page_file(&job.id, 0, "md"), text).unwrap();
            env.store.write_output(&job.id).unwrap().output.unwrap()
        };
        let first = write("One.", None);
        let second = write("Two.", Some(first.clone()));
        assert_eq!(second.path, env.output());
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "Two.");

        let listed = env.store.list().unwrap();
        assert_eq!(listed.len(), 1, "the job it replaced is gone");
        assert_eq!(listed[0].output, Some(second.clone()));

        // `first` no longer matches the file, as if the user had edited it.
        let beside = write("Three.", Some(first));
        assert_eq!(beside.path, env.dir.path().join("Notes-1.md"));
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "Two.");

        // Neither does a job with a failed page: the earlier text may be all there is.
        let new = NewJob {
            replaces: Some(second.clone()),
            ..env.new_job()
        };
        let job = env.store.create(new, 1).unwrap();
        let failed = Outcome::Failed("timed out".into());
        env.store.record(&job.id, 0, failed).unwrap();
        let output = env.store.write_output(&job.id).unwrap().output.unwrap();
        assert_eq!(output.path, env.dir.path().join("Notes-2.md"));
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "Two.");

        // Another format can't replace it either.
        let text = NewJob {
            replaces: Some(second),
            format: Format::Text,
            ..env.new_job()
        };
        let job = env.store.create(text, 1).unwrap();
        let output = env.store.write_output(&job.id).unwrap().output.unwrap();
        assert_eq!(output.path, env.dir.path().join("Notes.txt"));
    }

    #[tokio::test]
    async fn text_output_goes_to_the_output_folder() {
        let env = Env::new();
        let out = env.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let (worker, mut updates) = env.worker(FakeOcr::ok());
        worker
            .add(NewJob {
                output_dir: Some(out.clone()),
                format: Format::Text,
                ..env.new_job()
            })
            .unwrap();
        until(&mut updates, Job::is_finished).await;
        assert_eq!(
            fs::read_to_string(out.join("Notes.txt")).unwrap(),
            "--- Page 1 ---\nText 1.\n\n--- Page 2 ---\nText 2."
        );
    }

    #[tokio::test]
    async fn an_edit_updates_the_page_and_the_output() {
        let env = Env::new();
        let job = env.finished_job().await;
        let job = env
            .store
            .save_page_edit(&job.id, 1, "Fixed.", false)
            .unwrap();
        let content = fs::read_to_string(env.output()).unwrap();
        assert_eq!(content, "## Page 1\n\nText 1.\n\n## Page 2\n\nFixed.");
        assert_eq!(job.output.unwrap().sha256, sha256(content.as_bytes()));
        assert_eq!(
            env.store.page_text(&job.id, 1).unwrap().as_deref(),
            Some("Fixed.")
        );
        // A second edit is no conflict: the app wrote the file last.
        env.store
            .save_page_edit(&job.id, 0, "Also.", false)
            .unwrap();
    }

    #[tokio::test]
    async fn an_edit_after_an_outside_change_is_a_conflict() {
        let env = Env::new();
        let job = env.finished_job().await;
        fs::write(env.output(), "changed in Obsidian").unwrap();

        let err = env
            .store
            .save_page_edit(&job.id, 0, "Fixed.", false)
            .unwrap_err();
        assert!(
            matches!(&err, JobError::Conflict(path) if *path == env.output()),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(env.output()).unwrap(),
            "changed in Obsidian"
        );
        assert_eq!(
            env.store.page_text(&job.id, 0).unwrap().as_deref(),
            Some("Text 1.")
        );

        fs::remove_file(env.output()).unwrap();
        let err = env
            .store
            .save_page_edit(&job.id, 0, "Fixed.", false)
            .unwrap_err();
        assert!(
            matches!(err, JobError::Conflict(_)),
            "a deleted output is a change"
        );
    }

    #[tokio::test]
    async fn a_forced_edit_overwrites_the_outside_change() {
        let env = Env::new();
        let job = env.finished_job().await;
        fs::write(env.output(), "changed in Obsidian").unwrap();
        env.store
            .save_page_edit(&job.id, 0, "Fixed.", true)
            .unwrap();
        assert_eq!(
            fs::read_to_string(env.output()).unwrap(),
            "## Page 1\n\nFixed.\n\n## Page 2\n\nText 2."
        );
    }

    #[test]
    fn an_edit_made_during_ocr_is_kept() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 1).unwrap();
        env.store
            .save_page_edit(&job.id, 0, "Typed.", false)
            .unwrap();
        let job = env
            .store
            .record(&job.id, 0, Outcome::Text("From the model.".into()))
            .unwrap();
        assert_eq!(job.pages, [PageState::Done]);
        assert_eq!(
            env.store.page_text(&job.id, 0).unwrap().as_deref(),
            Some("Typed.")
        );
    }

    #[test]
    fn a_removed_job_gets_no_more_files() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 1).unwrap();
        env.store.remove(&job.id).unwrap();
        assert!(matches!(
            env.store.save_image(&job.id, 0, b"png"),
            Err(JobError::NotFound(_))
        ));
        assert!(matches!(
            env.store.record(&job.id, 0, Outcome::Text("x".into())),
            Err(JobError::NotFound(_))
        ));
        assert!(!env.store.job_dir(&job.id).exists());
    }

    #[test]
    fn a_failed_output_write_leaves_no_file() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 1).unwrap();
        fs::write(env.store.page_file(&job.id, 0, "md"), "Text.").unwrap();
        fs::create_dir(env.store.job_dir(&job.id).join("job.json.tmp")).unwrap();
        assert!(env.store.write_output(&job.id).is_err());
        assert!(!env.output().exists());
    }

    #[test]
    fn editing_a_failed_page_marks_it_done() {
        let env = Env::new();
        let job = env.store.create(env.new_job(), 1).unwrap();
        env.store
            .update(&job.id, |job| {
                job.pages[0] = PageState::Failed { reason: "x".into() }
            })
            .unwrap();
        let job = env
            .store
            .save_page_edit(&job.id, 0, "Typed.", false)
            .unwrap();
        assert_eq!(job.pages, [PageState::Done]);
        assert!(!job.is_finished(), "unfinished jobs write no output");
        assert!(matches!(
            env.store.save_page_edit(&job.id, 1, "", false),
            Err(JobError::NoSuchPage { index: 1, .. })
        ));
    }

    #[test]
    fn list_remove_and_clear_finished() {
        let env = Env::new();
        let a = env.store.create(env.new_job(), 1).unwrap();
        let b = env.store.create(env.new_job(), 1).unwrap();
        let c = env.store.create(env.new_job(), 1).unwrap();
        fs::create_dir(env.dir.path().join("jobs/1")).unwrap(); // a crashed create
        let ids = |store: &JobStore| -> Vec<String> {
            store
                .list()
                .unwrap()
                .into_iter()
                .map(|job| job.id)
                .collect()
        };
        assert_eq!(ids(&env.store), [a.id.clone(), b.id.clone(), c.id.clone()]);

        env.store.remove(&a.id).unwrap();
        assert!(!env.dir.path().join("jobs").join(&a.id).exists());
        assert!(matches!(
            env.store.remove(&a.id),
            Err(JobError::NotFound(_))
        ));

        env.store
            .update(&b.id, |job| {
                job.output = Some(Output {
                    path: "x".into(),
                    sha256: String::new(),
                })
            })
            .unwrap();
        env.store.clear_finished().unwrap();
        assert_eq!(ids(&env.store), [c.id]);
    }

    #[test]
    fn ids_cannot_leave_the_store() {
        let env = Env::new();
        for id in ["", "..", "../jobs", "/tmp"] {
            assert!(
                matches!(env.store.load(id), Err(JobError::NotFound(_))),
                "{id}"
            );
            assert!(
                matches!(env.store.remove(id), Err(JobError::NotFound(_))),
                "{id}"
            );
        }
    }

    #[test]
    fn empty_store_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            JobStore::new(dir.path().join("jobs"))
                .list()
                .unwrap()
                .is_empty()
        );
    }
}
