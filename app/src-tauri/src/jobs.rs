//! The job queue: one job per file, kept on disk so nothing is lost on a quit or crash.
//!
//! Layout under the store's folder:
//! `<id>/job.json` (the [`Job`]), `<id>/pages/NNN.png` and `<id>/pages/NNN.md`, numbered from 001,
//! and until the job is finished `<id>/source.pdf` or `source.note`, a copy of the file: the
//! original may change or move meanwhile.
//!
//! A job also serves as the memory of its file's pages. The next version of the file takes over the
//! text of the pages that look the same, so the latest job of each file is kept, hidden and without
//! its images, when the user clears the list.
//!
//! A single [`Worker`] processes jobs in order, one page at a time, because the GPU is the
//! bottleneck.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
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
use crate::postprocess::{
    Format, Meta, OutputOptions, PageText, assemble, mark_printed, merge_lines,
};
use crate::source::{FileType, Renderer, SourceError};

const JOB_FILE: &str = "job.json";

/// Turns a page image into text. [`Backend`] in the app, a fake in tests.
pub trait Ocr: Send + Sync {
    fn ocr_page<'a>(&'a self, png: &'a [u8]) -> BoxFuture<'a, Result<String, BackendError>>;

    /// The printed headings and labels on a page that was read as `text`, one per line.
    fn printed_text<'a>(
        &'a self,
        png: &'a [u8],
        text: &'a str,
    ) -> BoxFuture<'a, Result<String, BackendError>>;
}

impl Ocr for Backend {
    fn ocr_page<'a>(&'a self, png: &'a [u8]) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(Backend::ocr_page(self, png))
    }

    fn printed_text<'a>(
        &'a self,
        png: &'a [u8],
        text: &'a str,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(Backend::printed_text(self, png, text))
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

/// Where a file's output goes if the user chose an output folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputDir {
    /// The folder the user chose.
    pub root: PathBuf,
    /// That folder, or the subfolder that matches the file's place in the watch folder. Created
    /// when needed.
    pub dir: PathBuf,
}

/// What a new job needs, snapshotted so later settings changes don't affect it.
#[derive(Clone, Debug)]
pub struct NewJob {
    pub source: PathBuf,
    /// `None` writes the output next to the source file.
    pub output_dir: Option<OutputDir>,
    pub format: Format,
    pub frontmatter: bool,
    /// The model name, for the frontmatter.
    pub model: String,
    /// Page images' long edge in pixels.
    pub render_px: u32,
    /// `YYYY-MM-DD`, for the frontmatter.
    pub created: String,
    pub previous: Previous,
}

/// What the file's earlier version left.
#[derive(Clone, Debug, Default)]
pub struct Previous {
    /// The job whose pages to reuse, listed or not.
    pub job: Option<String>,
    /// The output to replace, unless it was changed outside the app or holds corrections that the
    /// new version has no place for.
    pub output: Option<Output>,
    /// That output holds corrections. Without the job, there is no telling which.
    pub corrected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub source: PathBuf,
    pub output_dir: PathBuf,
    /// The output folder the user chose, in which `output_dir` is created if it's missing. `None`
    /// for output next to the source file, and in jobs saved by older versions.
    #[serde(default)]
    pub output_root: Option<PathBuf>,
    pub format: Format,
    pub frontmatter: bool,
    pub model: String,
    pub render_px: u32,
    pub created: String,
    /// An earlier output of the same file, to be replaced unless it was changed since. Jobs saved
    /// by older versions don't have it.
    #[serde(default)]
    pub replaces: Option<Output>,
    /// The user has saved text for a page of this very job, so it holds work that can't be redone.
    /// Jobs saved by older versions don't say, so they count as edited.
    #[serde(default = "yes")]
    pub edited: bool,
    /// A newer version of the file took this job's place, or the user cleared it. It is no longer
    /// listed or processed, but kept until [`JobStore::purge`], as the user may be editing it and
    /// the file's next version may reuse its pages. Saving an edit brings it back.
    #[serde(default)]
    pub replaced: bool,
    /// One entry per page, in order.
    pub pages: Vec<PageState>,
    /// What each page looks like, or `None` if it couldn't be read. Empty for jobs saved by older
    /// versions, whose pages can't be reused.
    #[serde(default)]
    pub fingerprints: Vec<Option<String>>,
    /// The indexes of the pages with text saved by the user, here or in an earlier version.
    #[serde(default)]
    pub corrected: BTreeSet<usize>,
    /// How many pages took over their text from the file's earlier version.
    #[serde(default)]
    pub reused: usize,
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

    /// Whether a page has text saved by the user, here or in an earlier version.
    pub fn has_corrections(&self) -> bool {
        self.edited || !self.corrected.is_empty()
    }

    /// Whether the job wrote its output beside `known`, the file's output so far, because pages
    /// failed. That one then stays the output to replace.
    pub fn wrote_beside(&self, known: Option<&Output>) -> bool {
        self.has_failed_pages() && self.replaces.is_some() && known.is_some_and(unchanged)
    }

    /// Whether the job wrote something that `known`, the file's output so far, misses. The same
    /// content isn't news: `known` may say where the file was moved.
    pub fn has_newer_output(&self, known: Option<&Output>) -> bool {
        let sha256 = |output: &Output| output.sha256.clone();
        self.is_finished()
            && self.output.as_ref().map(sha256) != known.map(sha256)
            && !self.wrote_beside(known)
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

    /// Creates a job from a copy of the file, with the text of the pages that `fingerprints` shows
    /// to be the same as in the previous job. The others are left to read.
    pub fn create(
        &self,
        new: NewJob,
        fingerprints: impl FnOnce(&Path) -> Result<Vec<Option<String>>, SourceError>,
    ) -> Result<Job, JobError> {
        let (output_dir, output_root) = match new.output_dir {
            Some(OutputDir { root, dir }) => (dir, Some(root)),
            None => (parent(&new.source).to_owned(), None),
        };
        let mut job = Job {
            id: self.new_job_dir()?,
            source: new.source,
            output_dir,
            output_root,
            format: new.format,
            frontmatter: new.frontmatter,
            model: new.model,
            render_px: new.render_px,
            created: new.created,
            replaces: None,
            edited: false,
            replaced: false,
            pages: Vec::new(),
            fingerprints: Vec::new(),
            corrected: BTreeSet::new(),
            reused: 0,
            paused: None,
            output: None,
        };
        let created = self.fill(&mut job, new.previous, fingerprints);
        if created.is_err() {
            let _ = fs::remove_dir_all(self.job_dir(&job.id));
        }
        created.map(|()| job)
    }

    fn fill(
        &self,
        job: &mut Job,
        previous: Previous,
        fingerprints: impl FnOnce(&Path) -> Result<Vec<Option<String>>, SourceError>,
    ) -> Result<(), JobError> {
        let pages = self.job_dir(&job.id).join("pages");
        fs::create_dir(&pages).map_err(io_error(&pages))?;
        let copy = self.source_copy(job);
        fs::copy(&job.source, &copy).map_err(io_error(&job.source))?;
        // Taken from the copy, so they can't belong to another version than the pages read. Not
        // under the lock: for a long PDF this takes seconds.
        job.fingerprints = fingerprints(&copy)?;
        job.pages = vec![PageState::Pending; job.fingerprints.len()];

        let _guard = self.lock();
        let old = previous.job.and_then(|id| self.read(&id).ok());
        let replaceable = match &old {
            None => !previous.corrected,
            Some(old) => {
                self.reuse_pages(job, old) && (old.is_finished() || old.replaces.is_some())
            }
        };
        // The old job may have finished since `previous` was put together.
        let output = match old {
            Some(old) if old.has_newer_output(previous.output.as_ref()) => old.output,
            _ => previous.output,
        };
        job.replaces = output.filter(|_| replaceable);
        self.write(job)
    }

    /// Gives `job` the text of the pages of `old` that look the same. Returns whether that includes
    /// everything the user corrected; if so and `old` is unfinished, `job` takes its place.
    fn reuse_pages(&self, job: &mut Job, old: &Job) -> bool {
        let usable = |i: &usize| {
            old.pages.get(*i) == Some(&PageState::Done)
                && (old.corrected.contains(i)
                    || (old.model == job.model && old.format == job.format))
        };
        let mut used = BTreeSet::new();
        for index in 0..job.pages.len() {
            let Some(fingerprint) = &job.fingerprints[index] else {
                continue;
            };
            let same: Vec<usize> = (0..old.fingerprints.len())
                .filter(|i| old.fingerprints[*i].as_ref() == Some(fingerprint))
                .filter(usable)
                .collect();
            // Pages that look the same, such as blank ones, are paired in order.
            let Some(&from) = same.iter().find(|i| !used.contains(*i)).or(same.first()) else {
                continue;
            };
            let file = |job: &Job, index, ext| self.page_file(&job.id, index, ext);
            if fs::copy(file(old, from, "md"), file(job, index, "md")).is_err() {
                // The page is read again, over whatever was copied.
                let _ = fs::remove_file(file(job, index, "md"));
                continue;
            }
            // For the review view. Files are only ever replaced, so sharing one is safe.
            let (image, new_image) = (file(old, from, "png"), file(job, index, "png"));
            if fs::hard_link(&image, &new_image).is_err() && image.exists() {
                let _ = fs::copy(&image, &new_image);
            }
            used.insert(from);
            job.pages[index] = PageState::Done;
            job.reused += 1;
            if old.corrected.contains(&from) {
                job.corrected.insert(index);
            }
        }
        // An older version of the app didn't note which pages were edited.
        let all = used.is_superset(&old.corrected) && !(old.edited && old.corrected.is_empty());
        if all && !old.is_finished() && !old.replaced {
            let mut old = old.clone();
            old.replaced = true;
            let _ = self.write(&old); // otherwise both are finished
        }
        all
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

    /// The job with this id, listed or not, if it can be read.
    pub fn find(&self, id: &str) -> Option<Job> {
        let _guard = self.lock();
        self.read(id).ok()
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

    /// Points an unfinished job at its file's new place, with its output going to `output_dir` if
    /// the output folder is still the same, and at `output` there if it was to replace that. Returns
    /// whether there was such a job.
    pub fn relocate(
        &self,
        id: &str,
        source: &Path,
        output_dir: Option<&OutputDir>,
        output: Option<Output>,
    ) -> Result<bool, JobError> {
        let _guard = self.lock();
        let mut job = match self.read_current(id) {
            Err(JobError::NotFound(_) | JobError::Parse { .. }) => return Ok(false),
            job => job?,
        };
        if job.is_finished() {
            return Ok(false);
        }
        if job.output_root.is_some() {
            if let Some(new) = output_dir.filter(|new| Some(&new.root) == job.output_root.as_ref())
            {
                job.output_dir = new.dir.clone();
            }
        } else if job.source.parent() == Some(&job.output_dir) {
            job.output_dir = parent(source).to_owned();
        }
        job.source = source.to_owned();
        job.replaces = output.filter(|_| job.replaces.is_some());
        self.write(&job)?;
        Ok(true)
    }

    /// Moves the output of the file at `source` to the folder it belongs in, and points the jobs
    /// that wrote or replace it there. An output that was changed outside the app, or that isn't in
    /// the output folder, stays where it is. Returns the output's new place if it was moved.
    pub fn move_output(
        &self,
        output: &Output,
        source: &Path,
        to: &OutputDir,
    ) -> Result<Option<Output>, JobError> {
        let _guard = self.lock();
        let (old, dir) = (&output.path, &to.dir);
        if parent(old) == dir || !old.starts_with(&to.root) || !unchanged(output) {
            return Ok(None);
        }
        create_output_dir(&to.root, dir)?;
        let real = |path: &Path| fs::canonicalize(path).ok();
        let path = if real(parent(old)).is_some_and(|old| Some(old) == real(dir)) {
            // The same folder by another name, as after a change of case.
            dir.join(old.file_name().unwrap_or_default())
        } else {
            let ext = old.extension().unwrap_or_default().to_string_lossy();
            // Creating the file claims the name, so nothing else can be overwritten.
            let (path, _) = create_free(dir, &unnumbered_stem(old, source), &ext)?;
            if let Err(e) = fs::rename(old, &path) {
                let _ = fs::remove_file(&path);
                return Err(io_error(old)(e));
            }
            path
        };
        // From here on the file has moved, whatever fails. A job that isn't updated only gets a new
        // output.
        for mut job in self.read_all().unwrap_or_default() {
            let mut found = false;
            for known in [&mut job.output, &mut job.replaces].into_iter().flatten() {
                if known.path == *old {
                    known.path = path.clone();
                    found = true;
                }
            }
            if found {
                job.output_dir = dir.clone();
                job.output_root = Some(to.root.clone());
                let _ = self.write(&job);
            }
        }
        Ok(Some(Output {
            path,
            sha256: output.sha256.clone(),
        }))
    }

    /// Deletes the replaced jobs, except those in `keep`. Only for when none can be open in the
    /// review view.
    pub fn purge(&self, keep: &HashSet<String>) -> Result<(), JobError> {
        let _guard = self.lock();
        for job in self.read_all()? {
            if job.replaced && !keep.contains(&job.id) {
                let dir = self.job_dir(&job.id);
                fs::remove_dir_all(&dir).map_err(io_error(&dir))?;
            }
        }
        Ok(())
    }

    /// Takes every finished job off the list and deletes its images. The text stays until
    /// [`JobStore::purge`].
    pub fn hide_finished(&self) -> Result<(), JobError> {
        for job in self.list()?.iter().filter(|job| job.is_finished()) {
            self.update(&job.id, |job| job.replaced = true)?;
            for index in 0..job.pages.len() {
                let _ = fs::remove_file(self.page_file(&job.id, index, "png"));
            }
        }
        Ok(())
    }

    /// Deletes the job folders left by quitting while a file was being added, which hold a copy of
    /// it. Not recent ones: another running copy of the app may be filling them.
    pub fn remove_incomplete(&self) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let hour_ago = now
            .unwrap_or_default()
            .as_nanos()
            .saturating_sub(3_600_000_000_000);
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let created = entry
                .file_name()
                .to_str()
                .and_then(|id| id.parse::<u128>().ok());
            let dir = entry.path();
            if created.is_some_and(|created| created < hour_ago)
                && matches!(dir.join(JOB_FILE).try_exists(), Ok(false))
            {
                let _ = fs::remove_dir_all(dir);
            }
        }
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
        // The output's subfolder may be gone. Before anything is saved, as this can fail.
        if let (Some(output), Some(root), false) = (&job.output, &job.output_root, job.replaced) {
            create_output_dir(root, parent(&output.path))?;
        }
        write_atomic(&self.page_file(id, index, "md"), text.as_bytes())?;
        job.pages[index] = PageState::Done;
        job.edited = true;
        job.corrected.insert(index);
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
        if let Some(root) = &job.output_root {
            create_output_dir(root, &job.output_dir)?;
        }
        let stem = file_stem(&job.source);
        let (path, mut file) = create_free(&job.output_dir, &stem, extension(job))?;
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

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

/// Creates `dir` in the output folder `root`. A missing `root` is an error, as its disk may not be
/// connected.
fn create_output_dir(root: &Path, dir: &Path) -> Result<(), JobError> {
    fs::metadata(root).map_err(io_error(root))?;
    fs::create_dir_all(dir).map_err(io_error(dir))
}

/// Creates `<stem>.<ext>` in `dir`, with `-1`, `-2`, … added if a file of that name exists already.
fn create_free(dir: &Path, stem: &str, ext: &str) -> Result<(PathBuf, File), JobError> {
    (0..)
        .map(|n| match n {
            0 => dir.join(format!("{stem}.{ext}")),
            n => dir.join(format!("{stem}-{n}.{ext}")),
        })
        .find_map(
            |path| match OpenOptions::new().write(true).create_new(true).open(&path) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(io_error(&path)(e))),
                Ok(file) => Some(Ok((path, file))),
            },
        )
        .expect("the name search only ends by finding a name")
}

/// The output's name without the number it got because another file had that name.
fn unnumbered_stem(output: &Path, source: &Path) -> String {
    let (stem, plain) = (file_stem(output), file_stem(source));
    let number = stem
        .strip_prefix(&plain)
        .and_then(|rest| rest.strip_prefix('-'));
    match number {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => plain,
        _ => stem,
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
        let job = self
            .store
            .create(new, |file| self.renderer.fingerprints(file))?;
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
        let job = self.store.load(id)?;
        if job.paused.is_none() && !job.is_finished() {
            self.add_missing_images(&job).await?;
        }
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

    /// Renders the reused pages whose image was cleared, for the review view. A page can do without.
    async fn add_missing_images(&self, job: &Job) -> Result<(), JobError> {
        let mut added = false;
        for (index, page) in job.pages.iter().enumerate() {
            if job.reused > 0
                && *page == PageState::Done
                && !self.store.page_file(&job.id, index, "png").exists()
            {
                added |= self.render(job, index).await?.is_ok();
            }
        }
        if added {
            (self.notify)(&self.store.load(&job.id)?);
        }
        Ok(())
    }

    /// The file to read the job's pages from.
    fn source(&self, job: &Job) -> PathBuf {
        let copy = self.store.source_copy(job);
        if copy.exists() {
            copy
        } else {
            job.source.clone() // a job from an older version
        }
    }

    /// Whether there is nothing to read on a page. If that can't be told, the model gets it.
    async fn is_blank(&self, job: &Job, index: usize) -> bool {
        let (renderer, source) = (self.renderer.clone(), self.source(job));
        tokio::task::spawn_blocking(move || renderer.is_blank(source, index))
            .await
            .is_ok_and(|blank| blank.unwrap_or(false))
    }

    /// Renders and saves a page's image. Or, as the inner error, says how the page went instead.
    async fn render(&self, job: &Job, index: usize) -> Result<Result<Vec<u8>, Outcome>, JobError> {
        let (renderer, source) = (self.renderer.clone(), self.source(job));
        let px = job.render_px;
        let rendered =
            tokio::task::spawn_blocking(move || renderer.render(source, index, px)).await;
        Ok(match rendered {
            Ok(Ok(png)) => {
                self.store.save_image(&job.id, index, &png)?;
                Ok(png)
            }
            // The file was moved, deleted or replaced: no page will render.
            Ok(Err(e)) if e.affects_all_pages() => Err(Outcome::Pause(e.to_string())),
            Ok(Err(e)) => Err(Outcome::Failed(e.to_string())),
            Err(panic) => Err(Outcome::Failed(panic.to_string())),
        })
    }

    /// Render → OCR (retried once) → marking printed lines → line merging → saved. Reuses an image
    /// or text saved before a crash. Blank pages skip the model, which would repeat parts of the
    /// prompt.
    async fn page(&self, job: &Job, index: usize) -> Result<Outcome, JobError> {
        if self.store.page_file(&job.id, index, "md").exists() {
            return Ok(Outcome::Saved);
        }
        let png = match fs::read(self.store.page_file(&job.id, index, "png")) {
            Ok(png) => png,
            Err(_) => match self.render(job, index).await? {
                Ok(png) => png,
                Err(outcome) => return Ok(outcome),
            },
        };
        if self.is_blank(job, index).await {
            return Ok(Outcome::Text(String::new()));
        }
        let mut result = self.ocr.ocr_page(&png).await;
        if matches!(&result, Err(e) if !pauses(e)) {
            result = self.ocr.ocr_page(&png).await;
        }
        Ok(match result {
            Ok(raw) if raw.trim().is_empty() => Outcome::Text(String::new()),
            Ok(raw) => {
                let printed = match self.ocr.printed_text(&png, &raw).await {
                    Err(e) if pauses(&e) => return Ok(Outcome::Pause(e.to_string())),
                    // Without an answer, printed lines are merged like the others.
                    answer => answer.unwrap_or_default(),
                };
                Outcome::Text(merge_lines(&mark_printed(&raw, &printed, job.format)))
            }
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
        /// The printed text on each page, or `None` if the server is gone by then.
        printed: Option<&'static str>,
    }

    impl FakeOcr {
        fn new(
            script: impl Fn(usize) -> Option<Result<String, BackendError>> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                script: Box::new(script),
                printed: Some("NONE"),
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

        fn printed_text<'a>(
            &'a self,
            _png: &'a [u8],
            _text: &'a str,
        ) -> BoxFuture<'a, Result<String, BackendError>> {
            let gone = || BackendError::Unreachable("test".into());
            Box::pin(async move { self.printed.map(str::to_owned).ok_or_else(gone) })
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
                previous: Previous::default(),
            }
        }

        fn output(&self) -> PathBuf {
            self.dir.path().join("Notes.md")
        }

        /// A job whose pages match no others.
        fn create(&self, new: NewJob, page_count: usize) -> Job {
            let unknown = |_: &Path| Ok(vec![None; page_count]);
            self.store.create(new, unknown).unwrap()
        }

        /// A job after `previous`, with a page for each letter of `pages`: pages with the same one
        /// look the same.
        fn next(&self, previous: Option<&Job>, pages: &str) -> Job {
            let mut new = self.new_job();
            if let Some(job) = previous {
                new.previous = Previous {
                    job: Some(job.id.clone()),
                    output: job.output.clone(),
                    corrected: job.has_corrections(),
                };
            }
            self.create_with(new, pages)
        }

        fn create_with(&self, new: NewJob, pages: &str) -> Job {
            let known = |_: &Path| Ok(pages.chars().map(|c| Some(c.to_string())).collect());
            self.store.create(new, known).unwrap()
        }

        /// Records "<letter><tag>" as the text of every page still to be read, as the worker would,
        /// and writes the output. Returns the job and how many pages that were.
        fn read(&self, job: &Job, tag: &str) -> (Job, usize) {
            let pending = |i: &usize| job.pages[*i] == PageState::Pending;
            let pending: Vec<usize> = (0..job.pages.len()).filter(pending).collect();
            for &i in &pending {
                let text = format!("{}{tag}", job.fingerprints[i].as_ref().unwrap());
                self.store.record(&job.id, i, Outcome::Text(text)).unwrap();
            }
            (self.store.write_output(&job.id).unwrap(), pending.len())
        }

        fn texts(&self, job: &Job) -> Vec<String> {
            let text = |i| self.store.page_text(&job.id, i).unwrap();
            (0..job.pages.len()).filter_map(text).collect()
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

    fn replacing(output: Option<Output>) -> Previous {
        Previous {
            output,
            ..Previous::default()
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
    async fn blank_pages_get_no_text_and_skip_the_model() {
        let env = Env::new();
        let (note, pdf) = (env.dir.path().join("A.note"), env.dir.path().join("B.pdf"));
        fs::write(&note, crate::note::tests::with_pages("a\0")).unwrap();
        fs::write(&pdf, crate::pdf::tests::with_pages("a\0")).unwrap();
        for source in [note, pdf] {
            let ocr = FakeOcr::ok();
            let (worker, mut updates) = env.worker(ocr.clone());
            let new = NewJob {
                source,
                ..env.new_job()
            };
            let job = worker.add(new).unwrap();
            let done = until(&mut updates, Job::is_finished).await;
            assert_eq!(ocr.calls(), 1);
            assert_eq!(done.pages, vec![PageState::Done; 2]);
            let text = |index| env.store.page_text(&job.id, index).unwrap();
            assert_eq!(text(0).as_deref(), Some("Text 1."));
            assert_eq!(text(1).as_deref(), Some(""));
            assert!(env.store.page_image(&job.id, 1).unwrap().is_file());
        }
    }

    #[tokio::test]
    async fn printed_lines_become_headings_and_are_not_merged() {
        let env = Env::new();
        let ocr = Arc::new(FakeOcr {
            calls: AtomicUsize::new(0),
            script: Box::new(|_| Some(Ok("Grateful for\na sunny\nday".into()))),
            printed: Some("Grateful for"),
        });
        let (worker, mut updates) = env.worker(ocr);
        let job = worker.add(env.new_job()).unwrap();
        until(&mut updates, Job::is_finished).await;
        assert_eq!(
            env.store.page_text(&job.id, 0).unwrap().as_deref(),
            Some("## Grateful for\n\na sunny day")
        );
        let page = "### Grateful for\n\na sunny day";
        assert_eq!(
            fs::read_to_string(env.output()).unwrap(),
            format!("## Page 1\n\n{page}\n\n## Page 2\n\n{page}")
        );
    }

    #[tokio::test]
    async fn a_page_waits_if_the_server_stops_before_the_question_about_print() {
        let env = Env::new();
        let ocr = Arc::new(FakeOcr {
            calls: AtomicUsize::new(0),
            script: Box::new(|_| Some(Ok("Text.".into()))),
            printed: None,
        });
        let (worker, mut updates) = env.worker(ocr);
        worker.add(env.new_job()).unwrap();
        let job = until(&mut updates, |job| job.paused.is_some()).await;
        assert_eq!(job.pages, vec![PageState::Pending; 2]);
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
        let job = env.create(env.new_job(), 2);
        fs::write(&job.source, "something else").unwrap();
        let (_worker, mut updates) = env.worker(FakeOcr::ok());

        let finished = until(&mut updates, Job::is_finished).await;
        assert_eq!(finished.pages, vec![PageState::Done; 2]);
        assert!(!env.store.source_copy(&job).exists());
    }

    #[tokio::test]
    async fn a_missing_source_pdf_pauses_a_job_without_a_copy() {
        let env = Env::new();
        let job = env.create(env.new_job(), 2);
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
        let stuck = env.create(env.new_job(), 2);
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
        let job = env.create(env.new_job(), 2);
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
                previous: replacing(replaces),
                ..env.new_job()
            };
            let job = env.create(new, 1);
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
            previous: replacing(Some(second.clone())),
            ..env.new_job()
        };
        let job = env.create(new, 1);
        let failed = Outcome::Failed("timed out".into());
        env.store.record(&job.id, 0, failed).unwrap();
        let output = env.store.write_output(&job.id).unwrap().output.unwrap();
        assert_eq!(output.path, env.dir.path().join("Notes-2.md"));
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "Two.");

        // Another format can't replace it either.
        let text = NewJob {
            previous: replacing(Some(second)),
            format: Format::Text,
            ..env.new_job()
        };
        let job = env.create(text, 1);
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
                output_dir: Some(OutputDir {
                    root: out.clone(),
                    dir: out.clone(),
                }),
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
        let job = env.create(env.new_job(), 1);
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
        let job = env.create(env.new_job(), 1);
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
        let job = env.create(env.new_job(), 1);
        fs::write(env.store.page_file(&job.id, 0, "md"), "Text.").unwrap();
        fs::create_dir(env.store.job_dir(&job.id).join("job.json.tmp")).unwrap();
        assert!(env.store.write_output(&job.id).is_err());
        assert!(!env.output().exists());
    }

    #[test]
    fn editing_a_failed_page_marks_it_done() {
        let env = Env::new();
        let job = env.create(env.new_job(), 1);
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
    fn only_new_and_changed_pages_are_read() {
        for (pages, reads, texts) in [
            ("abc", 0, "a1 b1 c1"),
            ("abcd", 1, "a1 b1 c1 d2"), // added
            ("aXc", 1, "a1 X2 c1"),     // changed
            ("ac", 0, "a1 c1"),         // removed
            ("Xabc", 1, "X2 a1 b1 c1"), // inserted
            ("cab", 0, "c1 a1 b1"),     // reordered
            ("abca", 0, "a1 b1 c1 a1"), // duplicated
        ] {
            let env = Env::new();
            let (first, _) = env.read(&env.next(None, "abc"), "1");
            let second = env.next(Some(&first), pages);
            assert_eq!(second.reused, pages.len() - reads, "{pages}");
            let (second, read) = env.read(&second, "2");
            assert_eq!(read, reads, "{pages}");
            assert_eq!(env.texts(&second).join(" "), texts);
            assert_eq!(second.output.unwrap().path, env.output(), "{pages}");
        }
    }

    #[test]
    fn pages_that_look_the_same_keep_their_own_text() {
        let env = Env::new();
        let (first, _) = env.read(&env.next(None, "aba"), "1");
        env.store
            .save_page_edit(&first.id, 2, "last", false)
            .unwrap();
        let first = env.store.load(&first.id).unwrap();
        let second = env.next(Some(&first), "Xaba");
        let (second, _) = env.read(&second, "2");
        assert_eq!(env.texts(&second), ["X2", "a1", "b1", "last"]);
        assert_eq!(second.corrected, [3].into());
    }

    #[test]
    fn pages_that_failed_or_have_no_fingerprint_are_read_again() {
        let env = Env::new();
        let first = env.next(None, "ab");
        let failed = Outcome::Failed("timed out".into());
        env.store.record(&first.id, 0, failed).unwrap();
        let read = Outcome::Text("b1".into());
        env.store.record(&first.id, 1, read).unwrap();
        let first = env.store.write_output(&first.id).unwrap();
        let second = env.next(Some(&first), "ab");
        assert_eq!(second.pages, [PageState::Pending, PageState::Done]);

        let new = |job: &Job| NewJob {
            previous: Previous {
                job: Some(job.id.clone()),
                ..Previous::default()
            },
            ..env.new_job()
        };
        let unknown = env.create(new(&second), 2);
        assert_eq!(unknown.reused, 0);
        env.store
            .record(&unknown.id, 0, Outcome::Text("?".into()))
            .unwrap();
        assert_eq!(env.create(new(&unknown), 2).reused, 0);
    }

    #[test]
    fn corrections_carry_over_or_the_output_is_kept() {
        for (pages, carries_over) in [("abX", true), ("ba", true), ("bc", false), ("Xbc", false)] {
            let env = Env::new();
            let (first, _) = env.read(&env.next(None, "abc"), "1");
            let first = env
                .store
                .save_page_edit(&first.id, 0, "Fixed.", false)
                .unwrap();
            let (second, _) = env.read(&env.next(Some(&first), pages), "2");
            let output = fs::read_to_string(env.output()).unwrap();
            assert!(output.contains("Fixed."), "{pages}");
            let replaced = second.output.as_ref().unwrap().path == env.output();
            assert_eq!(replaced, carries_over, "{pages}");
            // And on to the version after that.
            if carries_over {
                assert!(!second.edited && second.has_corrections());
                let (third, _) = env.read(&env.next(Some(&second), "Za"), "3");
                assert_eq!(env.texts(&third), ["Z3", "Fixed."]);
                assert_eq!(third.output.unwrap().path, env.output());
            }
        }
    }

    #[test]
    fn an_output_changed_elsewhere_is_never_replaced() {
        let env = Env::new();
        let (first, _) = env.read(&env.next(None, "ab"), "1");
        let first = env
            .store
            .save_page_edit(&first.id, 0, "Fixed.", false)
            .unwrap();
        fs::write(env.output(), "Mine.").unwrap();
        let (second, _) = env.read(&env.next(Some(&first), "abc"), "2");
        assert_eq!(
            second.output.unwrap().path,
            env.dir.path().join("Notes-1.md")
        );
        assert_eq!(fs::read_to_string(env.output()).unwrap(), "Mine.");
    }

    #[test]
    fn corrections_the_new_version_cannot_find_protect_the_output() {
        // The job was removed, or is from an older version of the app.
        for removed in [true, false] {
            let env = Env::new();
            let (first, _) = env.read(&env.next(None, "ab"), "1");
            let first = env
                .store
                .save_page_edit(&first.id, 0, "Fixed.", false)
                .unwrap();
            if removed {
                env.store.remove(&first.id).unwrap();
            } else {
                let change = |job: &mut Job| {
                    job.fingerprints.clear();
                    job.corrected.clear();
                };
                env.store.update(&first.id, change).unwrap();
            }
            let second = env.next(Some(&first), "ab");
            assert_eq!((second.reused, second.replaces), (0, None));
        }
    }

    #[test]
    fn another_model_reads_all_but_the_corrected_pages() {
        let env = Env::new();
        let (first, _) = env.read(&env.next(None, "abc"), "1");
        let first = env
            .store
            .save_page_edit(&first.id, 1, "Fixed.", false)
            .unwrap();
        let new = NewJob {
            model: "other".into(),
            render_px: 128,
            previous: Previous {
                job: Some(first.id),
                output: first.output,
                corrected: true,
            },
            ..env.new_job()
        };
        let (second, read) = env.read(&env.create_with(new, "abc"), "2");
        assert_eq!(read, 2);
        assert_eq!(env.texts(&second), ["a2", "Fixed.", "c2"]);
        assert_eq!(second.output.unwrap().path, env.output());
    }

    #[test]
    fn another_format_reads_the_pages_again() {
        let env = Env::new();
        let (first, _) = env.read(&env.next(None, "ab"), "1");
        let new = NewJob {
            format: Format::Text, // no Markdown headings in it
            previous: Previous {
                job: Some(first.id),
                ..Previous::default()
            },
            ..env.new_job()
        };
        assert_eq!(env.create_with(new, "ab").reused, 0);
    }

    #[test]
    fn a_new_version_continues_from_an_unfinished_one() {
        let env = Env::new();
        let first = env.next(None, "abc");
        env.store
            .record(&first.id, 0, Outcome::Text("a1".into()))
            .unwrap();
        env.store
            .save_page_edit(&first.id, 1, "Typed.", false)
            .unwrap();
        let first = env.store.load(&first.id).unwrap();

        // Kept as long as something typed would get lost.
        assert_eq!(env.next(Some(&first), "acd").reused, 1);
        assert!(env.store.load(&first.id).is_ok());

        let second = env.next(Some(&first), "abcd");
        assert!(matches!(
            env.store.load(&first.id),
            Err(JobError::NotFound(_))
        ));
        let (second, read) = env.read(&second, "2");
        assert_eq!(read, 2);
        assert_eq!(env.texts(&second), ["a1", "Typed.", "c2", "d2"]);
    }

    #[test]
    fn an_unfinished_version_that_lost_corrections_does_not_pass_on_the_output() {
        let env = Env::new();
        let (first, _) = env.read(&env.next(None, "ab"), "1");
        let first = env
            .store
            .save_page_edit(&first.id, 0, "Fixed.", false)
            .unwrap();
        let second = env.next(Some(&first), "bc");
        assert_eq!(second.replaces, None);
        let new = NewJob {
            previous: Previous {
                job: Some(second.id),
                output: first.output,
                corrected: true,
            },
            ..env.new_job()
        };
        assert_eq!(env.create_with(new, "bcd").replaces, None);
    }

    #[tokio::test]
    async fn reused_pages_work_with_real_files_and_after_clearing() {
        let env = Env::new();
        let first = env.finished_job().await;
        env.store.hide_finished().unwrap();
        assert!(env.store.list().unwrap().is_empty());
        assert!(!env.store.page_image(&first.id, 0).unwrap().exists());

        // Quits before the worker gets to it.
        let mut new = env.new_job();
        new.previous.job = Some(first.id);
        new.previous.output = first.output;
        let fingerprints = |file: &Path| renderer().fingerprints(file);
        let second = env.store.create(new, fingerprints).unwrap();
        env.store.purge(&HashSet::new()).unwrap();

        let ocr = FakeOcr::ok();
        let (_worker, mut updates) = env.worker(ocr.clone());
        let job = until(&mut updates, Job::is_finished).await;
        assert_eq!((job.id, job.reused, ocr.calls()), (second.id.clone(), 2, 0));
        assert_eq!(fs::read_to_string(env.output()).unwrap(), BOTH_PAGES);
        assert!(env.store.page_image(&second.id, 1).unwrap().is_file());
    }

    #[tokio::test]
    async fn cleared_images_are_back_before_the_first_page_is_read() {
        let env = Env::new();
        let first = env.finished_job().await;
        env.store.hide_finished().unwrap();
        let mut new = env.new_job();
        new.previous.job = Some(first.id);
        let changed = |file: &Path| {
            let mut found = renderer().fingerprints(file)?;
            found[0] = Some("changed".into());
            Ok(found)
        };
        let second = env.store.create(new, changed).unwrap();
        let (_worker, mut updates) = env.worker(FakeOcr::new(|_| None)); // never answers
        let job = until(&mut updates, |_| true).await;
        assert_eq!(job.pages, [PageState::Pending, PageState::Done]);
        assert!(env.store.page_image(&second.id, 1).unwrap().is_file());
    }

    #[test]
    fn an_output_written_while_the_next_version_is_added_is_replaced() {
        let env = Env::new();
        let first = env.next(None, "ab");
        env.store
            .save_page_edit(&first.id, 0, "Fixed.", false)
            .unwrap();
        let first = env.store.load(&first.id).unwrap();
        let mut new = env.new_job();
        new.previous.job = Some(first.id.clone());
        let finishes_meanwhile = |_: &Path| {
            env.read(&first, "1");
            Ok(["a", "b", "c"].map(|c| Some(c.to_owned())).into())
        };
        let second = env.store.create(new, finishes_meanwhile).unwrap();
        let (second, _) = env.read(&second, "2");
        assert_eq!(second.output.unwrap().path, env.output());
        assert_eq!(
            env.texts(&env.store.list().unwrap()[0]),
            ["Fixed.", "b1", "c2"]
        );
    }

    #[test]
    fn folders_of_jobs_never_completed_are_deleted_once_old() {
        let env = Env::new();
        let kept = env.create(env.new_job(), 1);
        let recent = env.store.new_job_dir().unwrap();
        for old in ["1", "other"] {
            fs::create_dir(env.dir.path().join("jobs").join(old)).unwrap();
        }
        env.store.remove_incomplete();
        let left = fs::read_dir(env.dir.path().join("jobs")).unwrap();
        let mut left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [kept.id.as_str(), recent.as_str(), "other"]);
    }

    #[test]
    fn list_remove_and_clear_finished() {
        let env = Env::new();
        let a = env.create(env.new_job(), 1);
        let b = env.create(env.new_job(), 1);
        let c = env.create(env.new_job(), 1);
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
        env.store.hide_finished().unwrap();
        env.store.purge(&HashSet::new()).unwrap();
        assert!(env.store.find(&b.id).is_none());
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
