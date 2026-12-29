//! The watch folder: finds new and changed files, queues them, and remembers which output file
//! belongs to which, so an update replaces its earlier output.
//!
//! A `.note` and a PDF of the same name in the same folder are twins: one note and its export. They
//! share one output, and the `.note` is the one that's converted, because it's always up to date.
//! The PDF is used only if the app can't read the `.note`.
//!
//! That record is `watched.json` in the app data folder rather than part of the jobs, because
//! finished jobs can be removed. It also says which job holds the text of a file's pages, which is
//! kept when the user clears the list.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app::{App, AppError, Result, lock, output_dir};
use crate::jobs::{Job, JobError, JobStore, Output, Previous, unchanged, write_atomic};
use crate::models::hex;
use crate::source::FileType;

/// How often the watch folder is checked.
const SCAN_EVERY: Duration = Duration::from_secs(60);
/// How long a new or changed file must stay the same before it counts as fully written.
const SETTLE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("could not access {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not a valid record of the watch folder: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Save(#[from] JobError),
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> WatchError {
    let path = path.to_owned();
    move |source| WatchError::Io { path, source }
}

/// A file's size and modification time: a cheap sign that it may have changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    modified_ms: u64,
}

impl Stamp {
    fn of(path: &Path) -> Result<Self, WatchError> {
        let meta = fs::metadata(path).map_err(io_error(path))?;
        let modified = meta.modified().map_err(io_error(path))?;
        let since_epoch = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        Ok(Self {
            size: meta.len(),
            modified_ms: since_epoch.as_millis() as u64,
        })
    }
}

/// The SHA-256 of a file's content, read in parts because a year of notes can be around 1 GB.
pub(crate) fn hash(path: &Path) -> Result<String, WatchError> {
    let mut file = File::open(path).map_err(io_error(path))?;
    let (mut hash, mut buffer) = (Sha256::new(), vec![0; 1 << 20]);
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(hex(&hash.finalize())),
            Ok(length) => hash.update(&buffer[..length]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(io_error(path)(e)),
        }
    }
}

/// The supported files in `dir` and its subfolders, sorted. Hidden files and symbolic links are skipped,
/// and so are subfolders and files that can't be read.
fn list(dir: &Path) -> Result<Vec<(PathBuf, Stamp)>, WatchError> {
    let mut found = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(dir).map_err(io_error(dir))?.collect();
    while let Some(entry) = entries.pop() {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        // The record is JSON, so it can't hold a path that isn't Unicode.
        let (Ok(kind), Some(name)) = (entry.file_type(), path.file_name().and_then(|n| n.to_str()))
        else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if kind.is_dir() {
            entries.extend(fs::read_dir(&path).into_iter().flatten());
        } else if kind.is_file()
            && FileType::of(&path).is_some()
            && path.to_str().is_some()
            && let Ok(stamp) = Stamp::of(&path)
        {
            found.push((path, stamp));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// Whether `a` and `b` are a `.note` and a PDF of the same name.
fn are_twins(a: &Path, b: &Path) -> bool {
    FileType::of(a) != FileType::of(b) && a.file_stem() == b.file_stem() && a.parent() == b.parent()
}

/// What the app knows about one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    stamp: Stamp,
    /// Empty if the file couldn't be read, so that any content counts as new once it changes.
    sha256: String,
    /// The latest job made for it, if any. It holds the text of the pages.
    job: Option<String>,
    /// The job of an earlier version, if this one couldn't be read. A later one can still reuse its
    /// pages.
    #[serde(default)]
    previous: Option<String>,
    /// The output as the app first wrote it, or as it was when the next version came. An output
    /// edited elsewhere since doesn't match, and is never replaced.
    output: Option<Output>,
    /// The output holds text the user corrected in the app. It is replaced only by a version that
    /// takes over all of that.
    edited: bool,
    /// The first conversion's date, which later ones keep.
    created: Option<String>,
    /// The job read every page of this version.
    #[serde(default)]
    read: bool,
    /// A PDF left out because of its `.note`, which hasn't been read since. It's used after all
    /// if that fails.
    #[serde(default)]
    skipped: bool,
}

impl Entry {
    /// A file the app has done nothing with yet.
    fn new(stamp: Stamp, sha256: String) -> Self {
        Self {
            stamp,
            sha256,
            job: None,
            previous: None,
            output: None,
            edited: false,
            created: None,
            read: false,
            skipped: false,
        }
    }

    /// Takes over the output of a finished job. If pages failed, that was written beside the
    /// earlier output, which stays the one for the next version to replace.
    fn finish(&mut self, job: &Job) {
        self.read = !job.has_failed_pages();
        if !job.wrote_beside(self.output.as_ref()) {
            self.output = job.output.clone();
            self.edited = job.has_corrections();
        }
        self.created.get_or_insert_with(|| job.created.clone());
    }

    /// Notes the job made for this version, and the output it is to replace.
    fn start(&mut self, job: &Job) {
        self.job = Some(job.id.clone());
        self.previous = None;
        if job.replaces.is_some() {
            self.output = job.replaces.clone();
            self.edited |= job.has_corrections();
        }
    }

    /// What the job for this version continues from.
    fn left(&self) -> Previous {
        Previous {
            job: self.previous.clone(),
            output: self.output.clone(),
            corrected: self.edited,
        }
    }
}

type Files = BTreeMap<PathBuf, Entry>;

/// The entry for the file at `path`: its own, or that of the file it was before a rename or move.
fn find_known(files: &Files, path: &Path, sha256: &str) -> Option<PathBuf> {
    if files.contains_key(path) {
        return Some(path.to_owned());
    }
    if sha256.is_empty() {
        return None;
    }
    files
        .iter()
        .find(|(old, entry)| entry.sha256 == sha256 && was_renamed(old, path))
        .map(|(old, _)| old.clone())
}

/// Whether `old` is gone, or is `new` under a name that differs only in upper and lower case,
/// which most macOS and Windows disks still find.
fn was_renamed(old: &Path, new: &Path) -> bool {
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    matches!(fs::symlink_metadata(old), Err(e) if e.kind() == ErrorKind::NotFound)
        || (lower(old) == lower(new)
            && matches!((fs::canonicalize(old), fs::canonicalize(new)), (Ok(a), Ok(b)) if a == b))
}

/// The recorded twin of the file at `path`. It may be gone from the folder.
fn twin_of(files: &Files, path: &Path) -> Option<PathBuf> {
    files.keys().find(|other| are_twins(other, path)).cloned()
}

/// Where `output` would be if it had moved along with its source file, now at `source`.
fn beside(output: &Output, source: &Path) -> PathBuf {
    source.with_file_name(output.path.file_name().unwrap_or_default())
}

/// The record on disk. One user at a time: [`Record::open`] locks it.
pub struct Record {
    path: PathBuf,
    lock: Mutex<()>,
}

/// The record's content, locked until dropped. Changes are kept only by [`OpenRecord::save`].
pub struct OpenRecord<'a> {
    files: Files,
    path: &'a Path,
    _guard: MutexGuard<'a, ()>,
}

impl Record {
    /// The record in the app data folder, created on first save.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("watched.json"),
            lock: Mutex::new(()),
        }
    }

    fn open(&self) -> Result<OpenRecord<'_>, WatchError> {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        Ok(OpenRecord {
            files: read_files(&self.path)?,
            path: &self.path,
            _guard: guard,
        })
    }

    /// Like `open`, but a damaged record counts as empty. A copy of it is kept as
    /// `watched.json.bad`. Only for when the user says what to do with the files in the folder:
    /// a scan would convert them all again.
    fn open_or_empty(&self) -> Result<OpenRecord<'_>, WatchError> {
        match self.open() {
            Err(WatchError::Parse { .. }) => {
                let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
                let _ = fs::copy(&self.path, self.path.with_extension("json.bad"));
                Ok(OpenRecord {
                    files: Files::new(),
                    path: &self.path,
                    _guard: guard,
                })
            }
            opened => opened,
        }
    }

    /// The jobs that hold the text of a file's latest version.
    pub fn jobs(&self) -> Result<HashSet<String>, WatchError> {
        self.jobs_except("", None)
    }

    /// Like `jobs`, without those of the file at `source` or with the job `id`.
    pub fn jobs_except(
        &self,
        id: &str,
        source: Option<&Path>,
    ) -> Result<HashSet<String>, WatchError> {
        let record = self.open()?;
        let kept = record.files.iter().filter(|(path, entry)| {
            Some(path.as_path()) != source && entry.job.as_deref() != Some(id)
        });
        let ids = kept.flat_map(|(_, entry)| [&entry.job, &entry.previous]);
        Ok(ids.flatten().cloned().collect())
    }

    /// Notes the output of a finished job, if it was made for a watched file.
    pub fn finished(&self, store: &JobStore, job: &Job) -> Result<(), WatchError> {
        let mut record = self.open()?;
        // Read again: a scan may just have moved the output. The job may also be removed already.
        let job = store.find(&job.id).unwrap_or_else(|| job.clone());
        let entry = record
            .files
            .iter_mut()
            .find(|(_, entry)| entry.job.as_ref() == Some(&job.id));
        if let Some((path, entry)) = entry {
            entry.finish(&job);
            let (path, read) = (path.clone(), entry.read);
            if read
                && let Some(twin) = twin_of(&record.files, &path)
                && let Some(twin) = record.files.get_mut(&twin)
            {
                twin.skipped = false; // older than what was read now
            }
            record.save()?;
        }
        Ok(())
    }
}

impl OpenRecord<'_> {
    fn save(&self) -> Result<(), WatchError> {
        write_files(self.path, &self.files)
    }

    /// Saves an output's new place at once, without the other changes: those are lost if the scan
    /// fails later on, but the output has moved.
    fn save_move(&self, old: &Path, new: &Path) -> Result<(), WatchError> {
        let mut files = read_files(self.path)?;
        for output in files.values_mut().filter_map(|e| e.output.as_mut()) {
            if output.path == old {
                output.path = new.to_owned();
            }
        }
        write_files(self.path, &files)
    }
}

fn read_files(path: &Path) -> Result<Files, WatchError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| WatchError::Parse {
            path: path.to_owned(),
            source,
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Files::new()),
        Err(e) => Err(io_error(path)(e)),
    }
}

fn write_files(path: &Path, files: &Files) -> Result<(), WatchError> {
    let json = serde_json::to_vec_pretty(files).expect("listed paths are Unicode");
    Ok(write_atomic(path, &json)?)
}

/// What a check of the watch folder did.
#[derive(Debug, Default)]
pub struct Scan {
    /// Jobs were added, removed or changed.
    pub changed: bool,
    /// The files, or the folder, that couldn't be handled, and why.
    pub errors: Vec<(PathBuf, AppError)>,
}

impl App {
    /// How many notes in `dir` have no output, to ask whether to convert them. Twins count once.
    pub fn count_unconverted(&self, dir: &Path) -> Result<usize> {
        let found = list_hashed(dir)?;
        let mut record = self.watched.open_or_empty()?;
        self.adopt_jobs(&mut record.files, &found)?; // not saved: only asking
        Ok(found
            .iter()
            .filter(|(path, stamp, sha256)| {
                let counted_as_note = FileType::of(path) == Some(FileType::Pdf)
                    && found.iter().any(|(other, ..)| are_twins(other, path));
                !counted_as_note
                    && !self.twin_is_enough(&record.files, path, *stamp)
                    && !find_known(&record.files, path, sha256)
                        .is_some_and(|known| self.has_output(&record.files[&known], path))
            })
            .count())
    }

    /// Watches `dir`, or nothing if `None`. The files there that have no output are converted
    /// too if `convert_existing` is set, and otherwise only once they change.
    pub fn set_watch_folder(&self, dir: Option<PathBuf>, convert_existing: bool) -> Result<()> {
        let Some(dir) = dir else {
            return self.update_settings(|settings| settings.watch_dir = None);
        };
        let found = list_hashed(&dir)?;
        let mut record = self.watched.open_or_empty()?;
        self.adopt_jobs(&mut record.files, &found)?;
        for (path, stamp, sha256) in found {
            let convert_existing =
                convert_existing && !self.twin_is_enough(&record.files, &path, stamp);
            let known = find_known(&record.files, &path, &sha256);
            let entry = known.as_ref().map(|known| &record.files[known]);
            // Files left alone here are compared with their entry by the next scan, which
            // converts the changed ones.
            let leave = match entry {
                Some(entry) if convert_existing => self.has_output(entry, &path),
                Some(entry) => entry.output.is_some() || self.has_job(entry),
                None => convert_existing,
            };
            if leave {
                continue;
            }
            if let Some(known) = known {
                record.files.remove(&known);
            }
            if !convert_existing {
                record.files.insert(path, Entry::new(stamp, sha256));
            }
        }
        record.save()?;
        // Still under the record's lock, so a scan can't come between.
        self.update_settings(|settings| {
            settings.watch_dir = Some(dir);
            settings.notes_seen = true;
        })?;
        let _ = self.wake.send(());
        Ok(())
    }

    /// Whether the file now at `path` has an output file, or a job that may still write one.
    fn has_output(&self, entry: &Entry, path: &Path) -> bool {
        let exists = |output: &Output| output.path.exists() || beside(output, path).exists();
        entry.output.as_ref().is_some_and(exists) || (entry.output.is_none() && self.has_job(entry))
    }

    /// Whether the twin of the file at `path` has an output that is up to date for both. A
    /// `.note` changed after its PDF was exported has more to read.
    fn twin_is_enough(&self, files: &Files, path: &Path, stamp: Stamp) -> bool {
        twin_of(files, path).is_some_and(|twin| {
            let entry = &files[&twin];
            self.has_output(entry, &twin)
                && (FileType::of(path) == Some(FileType::Pdf)
                    || stamp.modified_ms <= entry.stamp.modified_ms)
        })
    }

    /// Whether the file at `path` is a PDF that isn't needed, because its `.note` was read or is
    /// still queued.
    fn is_covered(&self, files: &Files, path: &Path) -> bool {
        FileType::of(path) == Some(FileType::Pdf)
            && twin_of(files, path)
                .is_some_and(|note| note.exists() && self.is_read_or_queued(&files[&note]))
    }

    fn is_read_or_queued(&self, entry: &Entry) -> bool {
        let job = entry.job.as_ref().and_then(|id| self.store.load(id).ok());
        job.map_or(entry.read, |job| {
            !job.is_finished() || !job.has_failed_pages()
        })
    }

    /// Whether the PDF at `path` was skipped for a `.note` that then couldn't be read.
    fn is_needed_after_all(&self, files: &Files, path: &Path) -> bool {
        files.get(path).is_some_and(|entry| entry.skipped)
            && twin_of(files, path).is_some_and(|note| {
                let note = &files[&note];
                // Not if the user removed the note's job.
                (note.job.is_none() || self.has_job(note)) && !self.is_read_or_queued(note)
            })
    }

    fn has_job(&self, entry: &Entry) -> bool {
        let job = entry.job.as_ref();
        job.is_some_and(|id| self.store.load(id).is_ok())
    }

    /// Creates a job for a file added by hand, and records it so that a scan doesn't convert the
    /// same version again. A new version replaces the earlier output, as in a scan.
    pub(crate) fn create_and_record(&self, source: PathBuf) -> Result<Job> {
        let seen = Stamp::of(&source).and_then(|stamp| Ok((stamp, hash(&source)?)));
        // Held until the job is recorded. Adding a file works without the record too.
        let (Ok((stamp, sha256)), Ok(mut record), Some(_)) =
            (seen, self.watched.open(), source.to_str())
        else {
            return self.create_job(source, None, Previous::default());
        };
        let mut entry = Entry::new(stamp, sha256);
        if let Some(known) = record.files.get(&source) {
            if known.sha256 == entry.sha256 && (known.output.is_some() || self.has_job(known)) {
                return self.create_job(source, None, Previous::default()); // another copy, as asked
            }
            self.follow_up(&mut entry, known.clone())?;
        }
        if !self.is_covered(&record.files, &source) && self.page_count(&source).is_ok() {
            self.take_over_from_twin(&mut record.files, &source, &mut entry)?;
            self.move_output(&record, &mut entry, &source);
        }
        let job = self.create_job(source.clone(), entry.created.clone(), entry.left())?;
        entry.start(&job);
        record.files.insert(source, entry);
        let _ = record.save();
        Ok(job)
    }

    /// Ends the job for a file's earlier version, and has `entry`, its new version, continue from
    /// what that left. A job that holds the user's edits goes on until its pages are taken over.
    fn follow_up(&self, entry: &mut Entry, mut known: Entry) -> Result<()> {
        let previous = known.job.clone().or(known.previous.take());
        if let Some(id) = &previous {
            self.store.discard(id)?;
            self.catch_up(&mut known, id);
        }
        entry.previous = entry.previous.take().or(previous);
        entry.output = known.output;
        entry.edited = known.edited;
        entry.created = known.created;
        Ok(())
    }

    /// Adds what the record misses of the job `id`: what was corrected since it finished, and the
    /// whole output, or its new place, if the app quit right after writing or moving it.
    fn catch_up(&self, known: &mut Entry, id: &str) {
        let Some(job) = self.store.find(id) else {
            return;
        };
        if job.has_newer_output(known.output.as_ref()) {
            known.finish(&job);
        } else if let (Some(old), Some(new)) = (&mut known.output, job.output)
            && !old.path.exists()
            && old.sha256 == new.sha256
        {
            *old = new;
        }
    }

    /// Moves the unedited output of `entry`, for the file now at `source`, to the subfolder of the
    /// output folder that matches. One that can't be moved stays, and the next version is saved in
    /// the new place. Returns whether anything was moved.
    fn move_output(&self, record: &OpenRecord, entry: &mut Entry, source: &Path) -> bool {
        let Some(to) = output_dir(&self.settings(), source, entry.output.as_ref()) else {
            return false;
        };
        let move_to = |output: &Output| self.store.move_output(output, source, &to).ok().flatten();
        let moved = entry.output.as_ref().and_then(move_to);
        let any = moved.is_some();
        if let (Some(output), Some(moved)) = (&mut entry.output, moved) {
            let _ = record.save_move(&output.path, &moved.path);
            *output = moved;
        }
        // If pages failed, the job wrote another output beside that one.
        let beside = entry
            .job
            .as_ref()
            .and_then(|id| self.store.find(id)?.output);
        any | beside.as_ref().and_then(move_to).is_some()
    }

    /// Has `entry`, for the readable file at `path`, continue from what its twin left, if it has no
    /// output of its own. From then on the output is no longer the twin's.
    fn take_over_from_twin(&self, files: &mut Files, path: &Path, entry: &mut Entry) -> Result<()> {
        if entry.output.is_some() || entry.edited {
            return Ok(());
        }
        let Some(twin) = twin_of(files, path).and_then(|twin| files.get_mut(&twin)) else {
            return Ok(());
        };
        let mut seen = Entry::new(twin.stamp, twin.sha256.clone());
        seen.skipped = FileType::of(path) == Some(FileType::Note);
        self.follow_up(entry, std::mem::replace(twin, seen))
    }

    /// Notes the `.note` files in a watch folder chosen when the app only read PDFs, so that
    /// updating the app doesn't convert them all at once.
    fn mark_notes_seen(&self, dir: &Path) -> Result<()> {
        let mut found = list(dir)?;
        found.retain(|(path, _)| FileType::of(path) == Some(FileType::Note));
        let mut record = self.watched.open()?;
        for (path, stamp) in found {
            let sha256 = hash(&path).unwrap_or_default();
            record
                .files
                .entry(path)
                .or_insert_with(|| Entry::new(stamp, sha256));
        }
        record.save()?;
        self.update_settings(|settings| settings.notes_seen = true)
    }

    /// Adds the files that were converted before the record existed, going by the job list.
    fn adopt_jobs(&self, files: &mut Files, found: &[(PathBuf, Stamp, String)]) -> Result<()> {
        let jobs = self.store.list()?;
        for (path, stamp, sha256) in found {
            if find_known(files, path, sha256).is_some() {
                continue;
            }
            let Some(job) = jobs.iter().rfind(|job| job.source == *path) else {
                continue;
            };
            let mut entry = Entry::new(*stamp, sha256.clone());
            if stamp.modified_ms > job.created_ms() {
                entry = Entry::new(Stamp::default(), String::new()); // changed since
            }
            entry.job = Some(job.id.clone());
            if job.is_finished() {
                entry.finish(job);
            }
            files.insert(path.clone(), entry);
        }
        Ok(())
    }

    /// Checks the watch folder every minute, for as long as the app runs. Starts once a backend
    /// first runs. `report` gets each scan that changed jobs or has errors the one before
    /// didn't, with only those errors.
    pub fn watch(&self, report: impl Fn(&Scan)) {
        let woken = lock(&self.woken);
        if woken.recv().is_err() {
            return;
        }
        let mut last_errors = Vec::new();
        loop {
            let mut scan = self.scan_watch_folder(SETTLE);
            let errors: Vec<String> = scan.errors.iter().map(|(_, e)| e.to_string()).collect();
            scan.errors
                .retain(|(_, e)| !last_errors.contains(&e.to_string()));
            if scan.changed || !scan.errors.is_empty() {
                report(&scan);
            }
            last_errors = errors;
            if woken.recv_timeout(SCAN_EVERY) == Err(RecvTimeoutError::Disconnected) {
                return;
            }
        }
    }

    /// Queues the new and changed files in the watch folder. Those still changing after `settle`
    /// are left for the next scan.
    pub(crate) fn scan_watch_folder(&self, settle: Duration) -> Scan {
        let mut scan = Scan::default();
        let settings = self.settings();
        let (Some(dir), Some(_)) = (settings.watch_dir, settings.backend) else {
            return scan;
        };
        let marked = if settings.notes_seen {
            Ok(())
        } else {
            self.mark_notes_seen(&dir)
        };
        let changed = match marked.and_then(|()| self.changed_files(&dir)) {
            Ok(changed) => changed,
            Err(e) => {
                scan.errors.push((dir, e));
                return scan;
            }
        };
        if changed.is_empty() {
            return scan;
        }
        std::thread::sleep(settle);
        for (path, stamp) in changed {
            if !Stamp::of(&path).is_ok_and(|now| now == stamp) {
                continue;
            }
            match self.take_file(&dir, &path, stamp) {
                Ok(added) => scan.changed |= added,
                Err(e) => {
                    scan.changed = true; // its earlier job may be gone
                    scan.errors.push((path, e));
                }
            }
        }
        scan
    }

    fn changed_files(&self, dir: &Path) -> Result<Vec<(PathBuf, Stamp)>> {
        let mut found = list(dir)?;
        let record = self.watched.open()?;
        found.retain(|(path, stamp)| {
            record.files.get(path).is_none_or(|e| e.stamp != *stamp)
                || self.is_needed_after_all(&record.files, path)
        });
        // Notes first: whether a PDF is needed depends on its twin. Then the most recent first.
        found.sort_by_key(|(path, stamp)| {
            let is_note = FileType::of(path) == Some(FileType::Note);
            (!is_note, Reverse(stamp.modified_ms))
        });
        Ok(found)
    }

    /// Queues one new or changed file, unless its content was seen before. Returns whether the
    /// jobs changed.
    fn take_file(&self, dir: &Path, path: &Path, stamp: Stamp) -> Result<bool> {
        let sha256 = hash(path)?;
        let mut record = self.watched.open()?;
        // The folder may have been changed meanwhile, with this file marked as seen.
        if self.settings().watch_dir.as_deref() != Some(dir) {
            return Ok(false);
        }
        let mut entry = Entry::new(stamp, sha256);
        let covered = self.is_covered(&record.files, path);
        let needed_after_all = self.is_needed_after_all(&record.files, path);
        if let Some(old_path) = find_known(&record.files, path, &entry.sha256)
            && let Some(mut known) = record.files.remove(&old_path)
        {
            let moved = old_path != path;
            if moved
                && let Some(output) = &mut known.output
                && !output.path.exists()
            {
                let candidate = Output {
                    path: beside(output, path),
                    sha256: output.sha256.clone(),
                };
                if unchanged(&candidate) {
                    *output = candidate;
                }
            }
            if known.sha256 == entry.sha256 && !needed_after_all {
                let job = known.job.clone().filter(|_| moved);
                if let Some(id) = &job {
                    self.catch_up(&mut known, id);
                }
                let moved_output = moved && self.move_output(&record, &mut known, path);
                let moved_job = match &job {
                    Some(id) => {
                        let to = output_dir(&self.settings(), path, None);
                        let output = known.output.clone();
                        self.store.relocate(id, path, to.as_ref(), output)?
                    }
                    None => false,
                };
                known.stamp = stamp;
                record.files.insert(path.to_owned(), known);
                record.save()?;
                if moved_job && let Some(id) = &job {
                    self.enqueue(id)?; // in case it had paused
                }
                return Ok(moved_job || moved_output);
            }
            if covered {
                known.stamp = entry.stamp;
                known.sha256 = entry.sha256;
                entry = known;
            } else {
                self.follow_up(&mut entry, known)?;
            }
        }
        if covered {
            entry.skipped = true;
            record.files.insert(path.to_owned(), entry);
            record.save()?;
            return Ok(false);
        }
        if self.page_count(path).is_ok() {
            self.take_over_from_twin(&mut record.files, path, &mut entry)?;
            self.move_output(&record, &mut entry, path);
        }

        let job = match self.create_job(path.to_owned(), entry.created.clone(), entry.left()) {
            Ok(job) => job,
            Err(e) => {
                // Not a readable file: remembered, so it's tried again only once it changes.
                if matches!(&e, AppError::Source(e) if e.is_unreadable()) {
                    record.files.insert(path.to_owned(), entry);
                    record.save()?;
                }
                return Err(e);
            }
        };
        entry.start(&job);
        record.files.insert(path.to_owned(), entry);
        // Saved before the job is queued, or every scan would add it again.
        if let Err(e) = record.save() {
            let _ = self.store.remove(&job.id);
            return Err(e.into());
        }
        self.enqueue(&job.id)?;
        Ok(true)
    }
}

/// The files in `dir` with their hashes, which are empty for files that can't be read.
fn list_hashed(dir: &Path) -> Result<Vec<(PathBuf, Stamp, String)>> {
    Ok(list(dir)?
        .into_iter()
        .map(|(path, stamp)| {
            let sha256 = hash(&path).unwrap_or_default();
            (path, stamp, sha256)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{Env, ollama};
    use crate::settings::Settings;

    #[test]
    fn lists_pdfs_in_subfolders_but_nothing_hidden() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["work/2026", ".trash"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        for file in [
            "b.pdf",
            "a.PDF",
            "work/2026/c.pdf",
            "notes.md",
            ".b.pdf",
            ".trash/d.pdf",
        ] {
            fs::write(dir.path().join(file), "x").unwrap();
        }
        let found: Vec<PathBuf> = list(dir.path()).unwrap().into_iter().map(|f| f.0).collect();
        assert_eq!(
            found,
            ["a.PDF", "b.pdf", "work/2026/c.pdf"].map(|file| dir.path().join(file))
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.pdf"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("a.pdf"), dir.path().join("b.pdf")).unwrap();
        assert_eq!(list(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_folder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            list(&dir.path().join("gone")),
            Err(WatchError::Io { .. })
        ));
    }

    #[test]
    fn a_corrupt_record_is_an_error() {
        // Starting over instead would convert the whole folder again.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("watched.json"), "{not json").unwrap();
        assert!(matches!(
            Record::new(dir.path()).open(),
            Err(WatchError::Parse { .. })
        ));
    }

    /// An app with a running backend that watches an empty folder.
    async fn watching() -> (Env, PathBuf) {
        let env = Env::new("Text.").await;
        env.app.self_test(ollama()).await.unwrap();
        let inbox = env.dir.path().join("inbox");
        fs::create_dir(&inbox).unwrap();
        env.app.set_watch_folder(Some(inbox.clone()), true).unwrap();
        (env, inbox)
    }

    /// Saves the sample as `path`, with `version` added to make its content differ.
    fn save_note(path: &Path, version: &str) {
        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/sample.pdf");
        let mut bytes = fs::read(sample).unwrap();
        bytes.extend(format!("\n%{version}\n").bytes());
        fs::write(path, bytes).unwrap();
    }

    /// Saves a note or PDF with a page for each letter of `pages`.
    fn save_pages(path: &Path, pages: &str) {
        let bytes = match FileType::of(path) {
            Some(FileType::Note) => crate::note::tests::with_pages(pages),
            _ => crate::pdf::tests::with_pages(pages),
        };
        fs::write(path, bytes).unwrap();
    }

    /// How many pages the model read, without the self-test's.
    async fn pages_read(env: &Env) -> usize {
        let requests = env.ollama.received_requests().await.unwrap();
        // The question about printed text that follows each page has more messages.
        let read = requests.iter().filter(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["messages"].as_array().is_some_and(|m| m.len() == 1)
        });
        read.count() - 1
    }

    #[tokio::test]
    async fn only_the_changed_page_is_read_even_after_clearing() {
        for name in ["Plan.note", "Plan.pdf"] {
            let (mut env, inbox) = watching().await;
            let note = inbox.join(name);
            save_pages(&note, "abc");
            scan(&env.app);
            let first = env.finished().await;
            env.app
                .save_page_edit(&first.id, 0, "Fixed.", false)
                .unwrap();
            env.app.clear_finished().unwrap();
            assert!(env.app.list_jobs().unwrap().is_empty());
            assert_eq!(pages_read(&env).await, 3);

            save_pages(&note, "Xabc");
            assert!(scan(&env.app));
            let second = env.finished().await;
            assert_eq!((second.reused, pages_read(&env).await), (3, 4), "{name}");
            assert_eq!(second.output.unwrap().path, inbox.join("Plan.md"));

            // By hand, with the corrected page moved.
            save_pages(&note, "bacX");
            env.app.add_file(note).unwrap();
            assert_eq!(env.finished().await.reused, 4);
            assert_eq!(pages_read(&env).await, 4);
            let output = fs::read_to_string(inbox.join("Plan.md")).unwrap();
            assert!(output.contains("## Page 2\n\nFixed."), "{output}");
            assert!(!inbox.join("Plan-1.md").exists());
        }
    }

    #[tokio::test]
    async fn pages_are_reused_after_a_version_that_cannot_be_read() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.note");
        save_pages(&note, "ab");
        scan(&env.app);
        env.finished().await;
        env.app.clear_finished().unwrap();
        fs::write(&note, "noteSN_FILE_VER_20990001").unwrap();
        assert_eq!(env.app.scan_watch_folder(Duration::ZERO).errors.len(), 1);
        env.app.clear_finished().unwrap();
        save_pages(&note, "abc");
        scan(&env.app);
        assert_eq!(env.finished().await.reused, 2);
    }

    #[tokio::test]
    async fn removing_a_file_deletes_its_text_from_before_a_rename_or_its_note() {
        let (mut env, inbox) = watching().await;
        let jobs = env.dir.path().join("data/jobs");
        let count = || fs::read_dir(&jobs).unwrap().count();
        save_pages(&inbox.join("Other.pdf"), "x");
        scan(&env.app);
        env.finished().await;
        save_pages(&inbox.join("Plan.pdf"), "ab");
        scan(&env.app);
        env.finished().await;
        env.app.clear_finished().unwrap();
        fs::rename(inbox.join("Plan.pdf"), inbox.join("Trip.pdf")).unwrap();
        scan(&env.app);
        let copy = env.app.add_file(inbox.join("Trip.pdf")).unwrap();
        env.finished().await;
        assert_eq!(count(), 3);
        env.app.remove_job(&copy.id).unwrap();
        assert_eq!(count(), 1, "only the other file's");

        save_pages(&inbox.join("Twin.pdf"), "ab");
        scan(&env.app);
        env.finished().await;
        save_pages(&inbox.join("Twin.note"), "ab");
        scan(&env.app);
        let note = env.finished().await;
        assert_eq!(count(), 3);
        env.app.remove_job(&note.id).unwrap();
        assert_eq!(count(), 1);
    }

    #[tokio::test]
    async fn clearing_deletes_no_text_while_the_record_cannot_be_read() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.note");
        save_pages(&note, "ab");
        scan(&env.app);
        env.finished().await;
        let path = env.dir.path().join("data/watched.json");
        let record = fs::read(&path).unwrap();
        fs::write(&path, "{not json").unwrap();
        env.app.clear_finished().unwrap();
        assert!(env.app.list_jobs().unwrap().is_empty());
        fs::write(&path, record).unwrap();
        save_pages(&note, "abc");
        scan(&env.app);
        assert_eq!(env.finished().await.reused, 2);
    }

    #[tokio::test]
    async fn a_removed_job_leaves_no_text_and_its_corrected_output_is_kept() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.note");
        save_pages(&note, "ab");
        scan(&env.app);
        let first = env.finished().await;
        env.app
            .save_page_edit(&first.id, 0, "Fixed.", false)
            .unwrap();
        env.app.clear_finished().unwrap();
        env.app.stop_backend();
        save_pages(&note, "abc");
        scan(&env.app);
        let second = env.app.list_jobs().unwrap().remove(0);
        env.app.remove_job(&second.id).unwrap();
        let jobs = env.dir.path().join("data/jobs");
        assert_eq!(fs::read_dir(&jobs).unwrap().count(), 0);

        env.app.start_backend().await.unwrap();
        save_pages(&note, "abcd");
        scan(&env.app);
        let third = env.finished().await;
        assert_eq!(third.reused, 0);
        assert_eq!(third.output.unwrap().path, inbox.join("Plan-1.md"));
        let kept = fs::read_to_string(inbox.join("Plan.md")).unwrap();
        assert!(kept.contains("Fixed."));
    }

    fn scan(app: &App) -> bool {
        let scan = app.scan_watch_folder(Duration::ZERO);
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        scan.changed
    }

    #[tokio::test]
    async fn a_changed_note_replaces_its_output() {
        let (mut env, inbox) = watching().await;
        assert!(!scan(&env.app));
        save_note(&inbox.join("Plan.pdf"), "1");
        assert!(scan(&env.app));
        assert!(!scan(&env.app), "queued only once");
        let first = env.finished().await.output.unwrap();
        assert_eq!(first.path, inbox.join("Plan.md"));

        env.app.clear_finished().unwrap(); // the record outlives the job
        save_note(&inbox.join("Plan.pdf"), "version 2");
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.output.unwrap().path, first.path);
        assert!(!inbox.join("Plan-1.md").exists());
    }

    #[tokio::test]
    async fn an_edited_output_is_kept() {
        let (mut env, inbox) = watching().await;
        save_pages(&inbox.join("Plan.pdf"), "ab");
        scan(&env.app);
        let job = env.finished().await;
        // The page edited in the app then changes.
        env.app.save_page_edit(&job.id, 0, "Fixed.", false).unwrap();

        save_pages(&inbox.join("Plan.pdf"), "Xb");
        scan(&env.app);
        let beside = inbox.join("Plan-1.md");
        assert_eq!(env.finished().await.output.unwrap().path, beside);
        assert!(
            fs::read_to_string(inbox.join("Plan.md"))
                .unwrap()
                .contains("Fixed.")
        );

        // From then on, updates replace the new file.
        save_pages(&inbox.join("Plan.pdf"), "Xbc");
        scan(&env.app);
        assert_eq!(env.finished().await.output.unwrap().path, beside);
    }

    #[tokio::test]
    async fn touched_and_renamed_notes_are_not_converted_again() {
        let (mut env, inbox) = watching().await;
        let (old, new) = (inbox.join("Plan.pdf"), inbox.join("Project.pdf"));
        save_note(&old, "1");
        scan(&env.app);
        env.finished().await;

        let file = fs::File::options().write(true).open(&old).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        drop(file);
        assert!(!scan(&env.app));
        fs::rename(&old, &new).unwrap();
        assert!(!scan(&env.app));

        save_note(&new, "version 2");
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"), "keeps its name");
    }

    #[tokio::test]
    async fn a_note_changed_or_moved_while_queued_has_one_job() {
        let (env, inbox) = watching().await;
        env.app.stop_backend();
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        save_note(&inbox.join("Plan.pdf"), "version 2");
        assert!(scan(&env.app));
        assert_eq!(env.app.list_jobs().unwrap().len(), 1);

        fs::rename(inbox.join("Plan.pdf"), inbox.join("Project.pdf")).unwrap();
        assert!(scan(&env.app));
        let jobs = env.app.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].source, inbox.join("Project.pdf"));
    }

    #[tokio::test]
    async fn an_updated_note_keeps_its_first_date() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        env.finished().await;
        let mut record = env.app.watched.open().unwrap();
        record.files.get_mut(&note).unwrap().created = Some("2020-01-31".into());
        record.save().unwrap();
        drop(record);

        save_note(&note, "version 2");
        scan(&env.app);
        assert_eq!(env.finished().await.created, "2020-01-31");
    }

    #[tokio::test]
    async fn notes_already_in_the_folder_are_converted_only_if_asked() {
        let (env, inbox) = watching().await;
        env.app.stop_backend();
        save_note(&inbox.join("Old.pdf"), "1");
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        env.app
            .set_watch_folder(Some(inbox.clone()), false)
            .unwrap();
        assert!(!scan(&env.app));
        save_note(&inbox.join("New.pdf"), "2");
        assert!(scan(&env.app));

        // Old.pdf can still be converted by choosing the folder again. New.pdf has its job.
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        env.app.set_watch_folder(Some(inbox), true).unwrap();
        assert!(scan(&env.app));
        assert_eq!(env.app.list_jobs().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unreadable_pdf_is_reported_once_and_does_not_stop_the_others() {
        let (env, inbox) = watching().await;
        let bad = inbox.join("Bad.pdf");
        let worse = inbox.join("Worse.pdf");
        fs::write(&bad, "not a pdf").unwrap();
        fs::write(&worse, "nor is this").unwrap();
        save_note(&inbox.join("Good.pdf"), "1");
        let result = env.app.scan_watch_folder(Duration::ZERO);
        assert!(result.changed);
        let mut reported: Vec<_> = result.errors.into_iter().map(|(path, _)| path).collect();
        reported.sort(); // the most recent came first
        assert_eq!(reported, [bad.clone(), worse]);
        assert!(!scan(&env.app));

        save_note(&bad, "now it is one");
        assert!(scan(&env.app));
    }

    #[tokio::test]
    async fn a_file_still_being_written_waits_for_the_next_scan() {
        let (env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        let writer = std::thread::spawn({
            let note = note.clone();
            move || {
                std::thread::sleep(Duration::from_millis(200));
                save_note(&note, "still growing");
            }
        });
        assert!(
            !env.app
                .scan_watch_folder(Duration::from_millis(800))
                .changed
        );
        writer.join().unwrap();
        assert!(scan(&env.app));
    }

    #[tokio::test]
    async fn a_missing_watch_folder_is_reported() {
        let (env, inbox) = watching().await;
        fs::remove_dir(&inbox).unwrap();
        let scan = env.app.scan_watch_folder(Duration::ZERO);
        assert_eq!(scan.errors[0].0, inbox);
        env.app.set_watch_folder(None, false).unwrap();
        assert!(!self::scan(&env.app));
    }

    #[tokio::test]
    async fn edits_made_before_a_job_finishes_are_kept() {
        let (mut env, inbox) = watching().await;
        env.app.stop_backend();
        let note = inbox.join("Plan.pdf");
        save_pages(&note, "ab");
        scan(&env.app);
        let first = env.app.list_jobs().unwrap().remove(0);
        env.app
            .save_page_edit(&first.id, 0, "Typed.", false)
            .unwrap();

        // The edited page changes while its first version is still queued.
        save_pages(&note, "Xb");
        assert!(scan(&env.app));
        assert_eq!(env.app.list_jobs().unwrap().len(), 2);
        env.app.start_backend().await.unwrap();
        assert_eq!(env.finished().await.id, first.id);
        let beside = env.finished().await.output.unwrap().path;
        assert_eq!(beside, inbox.join("Plan-1.md"));

        save_pages(&note, "Xbc");
        scan(&env.app);
        assert_eq!(env.finished().await.output.unwrap().path, beside);
        let edited = fs::read_to_string(inbox.join("Plan.md")).unwrap();
        assert!(edited.contains("Typed."));
    }

    #[tokio::test]
    async fn an_output_with_edits_from_the_start_is_not_replaced() {
        let (mut env, inbox) = watching().await;
        env.app.stop_backend();
        let note = inbox.join("Plan.pdf");
        save_pages(&note, "ab");
        scan(&env.app);
        let id = env.app.list_jobs().unwrap().remove(0).id;
        env.app.save_page_edit(&id, 0, "Typed.", false).unwrap();
        env.app.start_backend().await.unwrap();
        env.finished().await;
        env.app.clear_finished().unwrap();

        save_pages(&note, "Xb");
        scan(&env.app);
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan-1.md"));
    }

    #[tokio::test]
    async fn only_new_ones_still_converts_updates_to_converted_notes() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        let output = env.finished().await.output.unwrap();

        env.app.set_watch_folder(None, false).unwrap();
        save_note(&inbox.join("Plan.pdf"), "version 2");
        save_note(&inbox.join("Other.pdf"), "3");
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        env.app.set_watch_folder(Some(inbox), false).unwrap();
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.output.unwrap().path, output.path);
        assert!(!env.dir.path().join("inbox/Other.md").exists());
    }

    #[tokio::test]
    async fn settings_saved_from_an_old_copy_keep_the_watch_folder() {
        let (env, inbox) = watching().await;
        let old = Settings {
            watch_dir: None,
            frontmatter: false,
            ..env.app.settings()
        };
        env.app.set_settings(old).await.unwrap();
        assert_eq!(env.app.settings().watch_dir, Some(inbox));
        assert!(!env.app.settings().frontmatter);
    }

    #[tokio::test]
    async fn restored_notes_without_outputs_are_converted_if_asked() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        env.app.clear_finished().unwrap();
        fs::remove_dir_all(&inbox).unwrap();

        let restored = env.dir.path().join("restored");
        fs::create_dir(&restored).unwrap();
        save_note(&restored.join("Plan.pdf"), "1");
        assert_eq!(env.app.count_unconverted(&restored).unwrap(), 1);
        env.app
            .set_watch_folder(Some(restored.clone()), true)
            .unwrap();
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, restored.join("Plan.md"));
    }

    #[tokio::test]
    async fn a_damaged_record_can_be_left_or_replaced() {
        let (env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        let record = env.dir.path().join("data/watched.json");
        fs::write(&record, "{not json").unwrap();
        let result = env.app.scan_watch_folder(Duration::ZERO);
        assert_eq!(result.errors.len(), 1);
        assert!(!result.changed);

        env.app.set_watch_folder(None, false).unwrap();
        assert_eq!(env.app.settings().watch_dir, None);
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        env.app.set_watch_folder(Some(inbox), false).unwrap();
        assert!(!scan(&env.app));
        assert!(record.with_extension("json.bad").exists());
    }

    #[tokio::test]
    async fn a_note_added_by_hand_is_not_converted_again() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        env.app.add_file(note.clone()).unwrap();
        assert!(!scan(&env.app));
        env.finished().await;
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 0);

        save_note(&note, "version 2");
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"));
    }

    #[tokio::test]
    async fn an_output_the_record_missed_is_still_replaced() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        let mut before = None;
        for version in ["1", "version 2", "the third version"] {
            save_note(&note, version);
            assert!(scan(&env.app));
            let output = env.finished().await.output.unwrap();
            assert_eq!(output.path, inbox.join("Plan.md"));
            // As if the app had quit right after writing the output.
            let mut record = env.app.watched.open().unwrap();
            record.files.get_mut(&note).unwrap().output = before.replace(output);
            record.save().unwrap();
        }
    }

    #[tokio::test]
    async fn outputs_that_move_with_their_notes_are_still_replaced() {
        let (mut env, inbox) = watching().await;
        let (old, new) = (inbox.join("work"), inbox.join("work-2026"));
        fs::create_dir(&old).unwrap();
        save_note(&old.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        fs::rename(&old, &new).unwrap();
        assert!(!scan(&env.app));

        save_note(&new.join("Plan.pdf"), "version 2");
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, new.join("Plan.md"));
    }

    #[tokio::test]
    async fn a_change_of_case_is_a_rename() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        fs::rename(inbox.join("plan.pdf"), inbox.join("Plan.pdf")).unwrap();
        assert!(!scan(&env.app));
        assert!(!scan(&env.app));
    }

    #[tokio::test]
    async fn a_renamed_watch_folder_keeps_its_outputs() {
        let (mut env, inbox) = watching().await;
        let out = env.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let settings = Settings {
            output_dir: Some(out.clone()),
            ..env.app.settings()
        };
        env.app.set_settings(settings).await.unwrap();
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;

        let tablet = env.dir.path().join("tablet");
        fs::rename(&inbox, &tablet).unwrap();
        assert_eq!(env.app.count_unconverted(&tablet).unwrap(), 0);
        env.app
            .set_watch_folder(Some(tablet.clone()), false)
            .unwrap();
        assert!(!scan(&env.app));
        save_note(&tablet.join("Plan.pdf"), "version 2");
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, out.join("Plan.md"));
    }

    /// Like `watching`, with an output folder.
    async fn watching_with_output() -> (Env, PathBuf, PathBuf) {
        let (env, inbox) = watching().await;
        let out = env.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        set_output(&env, &out).await;
        for folder in ["Work", "Personal"] {
            fs::create_dir(inbox.join(folder)).unwrap();
        }
        (env, inbox, out)
    }

    async fn set_output(env: &Env, dir: &Path) {
        let settings = Settings {
            output_dir: Some(dir.to_owned()),
            ..env.app.settings()
        };
        env.app.set_settings(settings).await.unwrap();
    }

    /// The files in `dir` and its subfolders, as relative paths with `/`.
    fn files_in(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut folders = vec![dir.to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(dir).unwrap().to_str().unwrap();
                    found.push(name.replace('\\', "/"));
                }
            }
        }
        found.sort();
        found
    }

    /// Makes the finished `job`, the record and the disk look as if the output was written to
    /// `path`, by a version of the app that didn't use subfolders.
    fn make_flat(env: &Env, job: &Job, path: &Path) {
        let old = job.output.clone().unwrap().path;
        fs::rename(&old, path).unwrap();
        for file in [
            env.dir.path().join("data/watched.json"),
            env.dir
                .path()
                .join("data/jobs")
                .join(&job.id)
                .join("job.json"),
        ] {
            let mut json: serde_json::Value =
                serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            let flatten = |entry: &mut serde_json::Value| {
                if entry["output"]["path"] == old.to_str().unwrap() {
                    entry["output"]["path"] = path.to_str().unwrap().into();
                }
            };
            if json.get("id").is_some() {
                flatten(&mut json);
                json["output_dir"] = path.parent().unwrap().to_str().unwrap().into();
                json.as_object_mut().unwrap().remove("output_root");
            } else {
                json.as_object_mut().unwrap().values_mut().for_each(flatten);
            }
            fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn outputs_get_the_folders_of_their_notes() {
        let (mut env, inbox, out) = watching_with_output().await;
        save_note(&inbox.join("Work/Plan.pdf"), "1");
        save_note(&inbox.join("Personal/Plan.pdf"), "2");
        save_note(&inbox.join("Plan.pdf"), "3");
        scan(&env.app);
        for _ in 0..3 {
            env.finished().await;
        }
        assert_eq!(
            files_in(&out),
            ["Personal/Plan.md", "Plan.md", "Work/Plan.md"]
        );

        save_note(&inbox.join("Work/Plan.pdf"), "version 2");
        scan(&env.app);
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, out.join("Work/Plan.md"));

        // By hand, from elsewhere and from the watch folder.
        let other = env.dir.path().join("Other.pdf");
        save_note(&other, "4");
        env.app.add_file(other).unwrap();
        env.finished().await;
        save_note(&inbox.join("Work/New.pdf"), "5");
        env.app.add_file(inbox.join("Work/New.pdf")).unwrap();
        env.finished().await;
        assert_eq!(
            files_in(&out),
            [
                "Other.md",
                "Personal/Plan.md",
                "Plan.md",
                "Work/New.md",
                "Work/Plan.md"
            ]
        );
    }

    #[tokio::test]
    async fn an_output_moves_along_with_its_note() {
        let (mut env, inbox, out) = watching_with_output().await;
        let (old, new) = (inbox.join("Work/Plan.pdf"), inbox.join("Personal/Plan.pdf"));
        save_pages(&old, "ab");
        scan(&env.app);
        let job = env.finished().await;
        // The record doesn't know about corrections in the app.
        env.app.save_page_edit(&job.id, 0, "Fixed.", false).unwrap();
        fs::create_dir(out.join("Personal")).unwrap();
        fs::write(out.join("Personal/Plan.md"), "mine").unwrap();

        fs::rename(&old, &new).unwrap();
        assert!(scan(&env.app));
        assert_eq!(files_in(&out), ["Personal/Plan-1.md", "Personal/Plan.md"]);
        assert_eq!(fs::read(out.join("Personal/Plan.md")).unwrap(), b"mine");
        let moved = out.join("Personal/Plan-1.md");
        assert_eq!(env.app.output_file(&job.id).unwrap(), moved);
        env.app
            .save_page_edit(&job.id, 0, "Better.", false)
            .unwrap();
        assert!(!scan(&env.app));

        save_pages(&new, "abc");
        scan(&env.app);
        let next = env.finished().await;
        assert_eq!((next.reused, next.output.unwrap().path), (2, moved.clone()));
        assert!(fs::read_to_string(moved).unwrap().contains("Better."));
        assert_eq!(files_in(&out), ["Personal/Plan-1.md", "Personal/Plan.md"]);
        assert_eq!(env.app.list_jobs().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_output_edited_elsewhere_stays_when_its_note_moves() {
        let (mut env, inbox, out) = watching_with_output().await;
        let new = inbox.join("Personal/Plan.pdf");
        save_note(&inbox.join("Work/Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        fs::write(out.join("Work/Plan.md"), "mine").unwrap();
        fs::rename(inbox.join("Work/Plan.pdf"), &new).unwrap();
        assert!(!scan(&env.app));
        assert_eq!(files_in(&out), ["Work/Plan.md"]);

        save_note(&new, "version 2");
        scan(&env.app);
        env.finished().await;
        assert_eq!(files_in(&out), ["Personal/Plan.md", "Work/Plan.md"]);
        assert_eq!(fs::read(out.join("Work/Plan.md")).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn a_note_moved_while_queued_is_saved_in_its_new_folder() {
        let (mut env, inbox, out) = watching_with_output().await;
        let (old, new) = (inbox.join("Work/Plan.pdf"), inbox.join("Personal/Plan.pdf"));
        save_note(&old, "1");
        scan(&env.app);
        env.finished().await;
        env.app.stop_backend();
        save_note(&old, "version 2");
        scan(&env.app);
        fs::rename(&old, &new).unwrap();
        assert!(scan(&env.app));
        assert_eq!(files_in(&out), ["Personal/Plan.md"], "the first version's");
        env.app.start_backend().await.unwrap();
        env.finished().await;
        assert_eq!(files_in(&out), ["Personal/Plan.md"]);
    }

    #[tokio::test]
    async fn an_earlier_flat_output_moves_when_its_note_is_updated() {
        let (mut env, inbox, out) = watching_with_output().await;
        let note = inbox.join("Work/Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let first = env.finished().await;
        make_flat(&env, &first, &out.join("Plan-1.md"));
        fs::write(out.join("Plan.md"), "another note").unwrap();
        assert!(!scan(&env.app));
        assert_eq!(files_in(&out), ["Plan-1.md", "Plan.md"]);

        save_note(&note, "version 2");
        scan(&env.app);
        let second = env.finished().await;
        assert_eq!(files_in(&out), ["Plan.md", "Work/Plan.md"]);
        assert_eq!(env.app.list_jobs().unwrap(), std::slice::from_ref(&second));

        // An edited one stays.
        let flat = out.join("Plan-1.md");
        make_flat(&env, &second, &flat);
        fs::write(&flat, "mine").unwrap();
        save_note(&note, "version 3");
        scan(&env.app);
        env.finished().await;
        assert_eq!(files_in(&out), ["Plan-1.md", "Plan.md", "Work/Plan.md"]);
        assert_eq!(fs::read(&flat).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn twins_share_an_output_in_their_folder() {
        let (mut env, inbox, out) = watching_with_output().await;
        save_pages(&inbox.join("Work/Plan.pdf"), "ab");
        scan(&env.app);
        let pdf = env.finished().await;
        make_flat(&env, &pdf, &out.join("Plan.md"));
        save_pages(&inbox.join("Work/Plan.note"), "ab");
        scan(&env.app);
        env.finished().await;
        assert_eq!(files_in(&out), ["Work/Plan.md"]);

        for name in ["Plan.pdf", "Plan.note"] {
            let new = inbox.join("Personal").join(name);
            fs::rename(inbox.join("Work").join(name), new).unwrap();
        }
        assert!(scan(&env.app));
        assert_eq!(files_in(&out), ["Personal/Plan.md"]);
        save_pages(&inbox.join("Personal/Plan.note"), "abc");
        scan(&env.app);
        env.finished().await;
        assert_eq!(files_in(&out), ["Personal/Plan.md"]);
    }

    #[tokio::test]
    async fn a_folder_that_changes_case_keeps_its_outputs() {
        let (mut env, inbox, out) = watching_with_output().await;
        save_note(&inbox.join("Work/Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        fs::rename(inbox.join("Work"), inbox.join("work")).unwrap();
        scan(&env.app);
        save_note(&inbox.join("work/Plan.pdf"), "version 2");
        scan(&env.app);
        env.finished().await;
        let files = files_in(&out);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].to_lowercase(), "work/plan.md");
    }

    #[tokio::test]
    async fn a_missing_output_folder_is_not_created() {
        let (mut env, inbox, out) = watching_with_output().await;
        fs::remove_dir(&out).unwrap();
        save_note(&inbox.join("Work/Plan.pdf"), "1");
        scan(&env.app);
        env.paused().await;
        assert!(!out.exists());
    }

    #[tokio::test]
    async fn an_output_keeps_its_folder_once_nothing_is_watched() {
        let (mut env, inbox, out) = watching_with_output().await;
        let note = inbox.join("Work/Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        env.finished().await;
        env.app.set_watch_folder(None, false).unwrap();
        save_note(&note, "version 2");
        env.app.add_file(note).unwrap();
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, out.join("Work/Plan.md"));
        assert_eq!(files_in(&out), ["Work/Plan.md"]);
    }

    #[tokio::test]
    async fn an_edit_can_be_saved_after_its_output_folder_was_deleted() {
        let (mut env, inbox, out) = watching_with_output().await;
        save_note(&inbox.join("Work/Plan.pdf"), "1");
        scan(&env.app);
        let id = env.finished().await.id;
        fs::remove_dir_all(out.join("Work")).unwrap();
        assert!(env.app.save_page_edit(&id, 0, "Fixed.", false).is_err());
        env.app.save_page_edit(&id, 0, "Fixed.", true).unwrap();
        let output = fs::read_to_string(out.join("Work/Plan.md")).unwrap();
        assert!(output.contains("Fixed."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_moved_output_is_not_lost_if_the_next_job_cannot_be_created() {
        use std::os::unix::fs::PermissionsExt;
        let (mut env, inbox, out) = watching_with_output().await;
        let note = inbox.join("Work/Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let first = env.finished().await;
        make_flat(&env, &first, &out.join("Plan.md"));
        env.app.remove_job(&first.id).unwrap();

        let jobs = env.dir.path().join("data/jobs");
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o555)).unwrap();
        save_note(&note, "version 2");
        let errors = env.app.scan_watch_folder(Duration::ZERO).errors;
        fs::set_permissions(&jobs, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(files_in(&out), ["Work/Plan.md"]);

        assert!(scan(&env.app));
        env.finished().await;
        assert_eq!(files_in(&out), ["Work/Plan.md"]);
    }

    #[tokio::test]
    async fn the_output_of_a_job_removed_right_away_is_recorded() {
        let (mut env, inbox, _) = watching_with_output().await;
        let note = inbox.join("Work/Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let job = env.finished().await;
        let mut record = env.app.watched.open().unwrap();
        record.files.get_mut(&note).unwrap().output = None;
        record.save().unwrap();
        drop(record);
        env.app.store.remove(&job.id).unwrap();
        env.app.watched.finished(&env.app.store, &job).unwrap();
        let record = env.app.watched.open().unwrap();
        assert_eq!(record.files[&note].output, job.output);
    }

    #[tokio::test]
    async fn without_an_output_folder_a_moved_note_leaves_its_output() {
        let (mut env, inbox) = watching().await;
        fs::create_dir(inbox.join("Work")).unwrap();
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        fs::rename(inbox.join("Plan.pdf"), inbox.join("Work/Plan.pdf")).unwrap();
        assert!(!scan(&env.app));
        assert!(inbox.join("Plan.md").exists());
    }

    #[tokio::test]
    async fn a_replaced_job_open_in_review_can_still_be_saved() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let old = env.finished().await;
        save_note(&note, "version 2");
        scan(&env.app);
        let new = env.finished().await;
        assert_eq!(new.output.as_ref().unwrap().path, inbox.join("Plan.md"));
        assert_eq!(env.app.list_jobs().unwrap(), [new]);

        let saved = env.app.save_page_edit(&old.id, 0, "Typed.", false).unwrap();
        let path = saved.output.unwrap().path;
        assert_eq!(path, inbox.join("Plan-1.md"));
        assert!(fs::read_to_string(path).unwrap().contains("Typed."));
        let current = fs::read_to_string(inbox.join("Plan.md")).unwrap();
        assert!(!current.contains("Typed."));
        assert_eq!(env.app.list_jobs().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unfinished_replaced_job_is_finished_once_saved() {
        let (mut env, inbox) = watching().await;
        env.app.stop_backend();
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let old = env.app.list_jobs().unwrap().remove(0);
        save_note(&note, "version 2");
        scan(&env.app);
        env.app.start_backend().await.unwrap();
        assert_ne!(env.finished().await.id, old.id);

        env.app.save_page_edit(&old.id, 0, "Typed.", false).unwrap();
        let finished = env.finished().await;
        assert_eq!(finished.id, old.id);
        assert_eq!(finished.output.unwrap().path, inbox.join("Plan-1.md"));
    }

    #[tokio::test]
    async fn replaced_jobs_are_purged_with_the_finished_ones() {
        let (mut env, inbox) = watching().await;
        for version in ["1", "version 2"] {
            save_note(&inbox.join("Plan.pdf"), version);
            scan(&env.app);
            env.finished().await;
        }
        let jobs = env.dir.path().join("data/jobs");
        assert_eq!(fs::read_dir(&jobs).unwrap().count(), 2);
        env.app.clear_finished().unwrap();
        // The latest one still holds the text of the pages.
        assert_eq!(fs::read_dir(&jobs).unwrap().count(), 1);
        assert!(env.app.list_jobs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_version_added_by_hand_replaces_the_output() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        env.finished().await;
        save_note(&note, "version 2");
        env.app.add_file(note).unwrap();
        assert!(!scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"));
    }

    #[test]
    fn an_output_with_failed_pages_does_not_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let output = |name: &str| Output {
            path: dir.path().join(name),
            sha256: crate::jobs::sha256(b"text"),
        };
        fs::write(dir.path().join("Plan.md"), "text").unwrap();
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "id": "1", "source": "Plan.pdf", "output_dir": "", "format": "Markdown",
            "frontmatter": false, "model": "m", "render_px": 1, "created": "2026-12-22",
            "edited": false, "pages": [{"Failed": {"reason": "timed out"}}], "paused": null,
        }))
        .unwrap();
        let mut entry = Entry::new(Stamp::default(), String::new());

        job.output = Some(output("Plan.md"));
        entry.finish(&job);
        assert_eq!(entry.output, Some(output("Plan.md")), "the first one");

        job.replaces = Some(output("Plan.md"));
        job.output = Some(output("Plan-1.md"));
        entry.finish(&job);
        assert_eq!(entry.output, Some(output("Plan.md")));

        job.pages = vec![crate::jobs::PageState::Done];
        entry.finish(&job);
        assert_eq!(entry.output, Some(output("Plan-1.md")));
    }

    #[tokio::test]
    async fn notes_converted_before_the_record_existed_are_known() {
        let (mut env, inbox) = watching().await;
        for name in ["Plan.pdf", "Changed.pdf"] {
            save_note(&inbox.join(name), name);
            scan(&env.app);
            env.finished().await;
        }
        fs::remove_file(env.dir.path().join("data/watched.json")).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        save_note(&inbox.join("Changed.pdf"), "version 2");

        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 0);
        env.app.set_watch_folder(Some(inbox.clone()), true).unwrap();
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Changed.md"));
        assert!(!inbox.join("Plan-1.md").exists());
    }

    #[tokio::test]
    async fn a_damaged_job_does_not_block_its_note() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        scan(&env.app);
        let id = env.finished().await.id;
        let file = env.dir.path().join("data/jobs").join(id).join("job.json");
        fs::write(file, "{not json").unwrap();
        save_note(&note, "version 2");
        assert!(scan(&env.app));
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_new_ones_covers_files_that_cannot_be_read_yet() {
        use std::os::unix::fs::PermissionsExt;
        let (env, inbox) = watching().await;
        let note = inbox.join("Plan.pdf");
        save_note(&note, "1");
        let allow = |mode| fs::set_permissions(&note, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        env.app
            .set_watch_folder(Some(inbox.clone()), false)
            .unwrap();
        allow(0o600);
        assert!(!scan(&env.app));
        save_note(&note, "version 2");
        assert!(scan(&env.app));
    }

    fn save_real_note(path: &Path, version: &str) {
        fs::write(path, crate::note::tests::sample(version)).unwrap();
    }

    fn set_modified(path: &Path, secs: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// A note that opens, but whose only page can't be drawn.
    fn save_undrawable_note(path: &Path) {
        fs::write(path, crate::note::tests::undrawable()).unwrap();
    }

    #[tokio::test]
    async fn the_pdf_is_used_if_the_pages_of_its_note_fail() {
        let (mut env, inbox) = watching().await;
        save_undrawable_note(&inbox.join("Plan.note"));
        save_note(&inbox.join("Plan.pdf"), "1"); // skipped while the note is queued
        assert!(scan(&env.app));
        assert!(env.finished().await.has_failed_pages());
        assert!(scan(&env.app));
        let job = env.finished().await;
        assert_eq!(job.source, inbox.join("Plan.pdf"));
        assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));
        assert!(!scan(&env.app));

        // Exported only after the failed job was cleared.
        save_undrawable_note(&inbox.join("Late.note"));
        scan(&env.app);
        env.finished().await;
        env.app.clear_finished().unwrap();
        save_note(&inbox.join("Late.pdf"), "1");
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.source, inbox.join("Late.pdf"));
    }

    #[tokio::test]
    async fn a_pdf_is_used_if_the_job_of_its_note_was_removed() {
        let (env, inbox) = watching().await;
        env.app.stop_backend();
        save_real_note(&inbox.join("Plan.note"), "1");
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.app
            .remove_job(&env.app.list_jobs().unwrap()[0].id)
            .unwrap();
        assert!(!scan(&env.app), "nothing new since the user removed it");
        save_note(&inbox.join("Plan.pdf"), "version 2");
        assert!(scan(&env.app));
    }

    #[tokio::test]
    async fn a_pdf_that_came_before_its_unreadable_note_is_used() {
        let (mut env, inbox) = watching().await;
        let (note, pdf) = (inbox.join("Plan.note"), inbox.join("Plan.pdf"));
        save_real_note(&note, "1");
        save_note(&pdf, "1");
        scan(&env.app);
        env.finished().await;

        // The PDF is from before the last version that was read, so it stays out.
        fs::write(&note, "noteSN_FILE_VER_20990001").unwrap();
        assert_eq!(env.app.scan_watch_folder(Duration::ZERO).errors.len(), 1);
        assert!(!scan(&env.app));

        save_real_note(&note, "version 2");
        scan(&env.app);
        env.finished().await;
        save_note(&pdf, "the third version");
        assert!(!scan(&env.app));
        fs::write(&note, "noteSN_FILE_VER_20990001, version 3").unwrap();
        let result = env.app.scan_watch_folder(Duration::ZERO);
        assert_eq!(result.errors.len(), 1);
        assert!(scan(&env.app));
        let job = env.finished().await;
        assert_eq!(job.source, pdf);
        assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));
    }

    #[tokio::test]
    async fn a_note_added_by_hand_takes_over_the_output_of_its_pdf() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        save_real_note(&inbox.join("Plan.note"), "1");
        env.app.add_file(inbox.join("Plan.note")).unwrap();
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"));
        assert!(!scan(&env.app));

        // The PDF by hand is a copy, as asked: the output stays the note's.
        env.app.add_file(inbox.join("Plan.pdf")).unwrap();
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan-1.md"));
        save_real_note(&inbox.join("Plan.note"), "version 2");
        scan(&env.app);
        let output = env.finished().await.output.unwrap();
        assert_eq!(output.path, inbox.join("Plan.md"));
    }

    #[tokio::test]
    async fn a_note_newer_than_its_converted_pdf_counts_as_unconverted() {
        let (mut env, inbox) = watching().await;
        let (note, pdf) = (inbox.join("Plan.note"), inbox.join("Plan.pdf"));
        save_note(&pdf, "1");
        set_modified(&pdf, 2000);
        scan(&env.app);
        env.finished().await;
        env.app.set_watch_folder(None, false).unwrap();
        save_real_note(&note, "1");
        for (modified, unconverted) in [(1000, 0), (3000, 1)] {
            set_modified(&note, modified);
            assert_eq!(env.app.count_unconverted(&inbox).unwrap(), unconverted);
            env.app.set_watch_folder(Some(inbox.clone()), true).unwrap();
            assert_eq!(scan(&env.app), unconverted == 1);
        }
        assert_eq!(env.finished().await.source, note);
    }

    #[tokio::test]
    async fn a_note_file_is_converted_and_updated_like_a_pdf() {
        let (mut env, inbox) = watching().await;
        let note = inbox.join("Plan.note");
        for version in ["1", "version 2"] {
            save_real_note(&note, version);
            assert!(scan(&env.app));
            let job = env.finished().await;
            assert_eq!(job.pages.len(), 2);
            assert!(!job.has_failed_pages());
            assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));
        }
    }

    #[tokio::test]
    async fn a_note_is_converted_instead_of_its_pdf() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        save_real_note(&inbox.join("Plan.note"), "1");
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1);
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.source, inbox.join("Plan.note"));
        save_note(&inbox.join("Plan.pdf"), "version 2");
        assert!(!scan(&env.app));
        assert_eq!(env.app.list_jobs().unwrap().len(), 1);
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 0);

        // Without the note, its PDF continues from there.
        fs::remove_file(inbox.join("Plan.note")).unwrap();
        save_note(&inbox.join("Plan.pdf"), "the third version");
        assert!(scan(&env.app));
        let job = env.finished().await;
        assert_eq!(job.source, inbox.join("Plan.pdf"));
        assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));
        assert!(!inbox.join("Plan-1.md").exists());
    }

    #[tokio::test]
    async fn a_note_takes_over_the_output_of_its_pdf() {
        let (mut env, inbox) = watching().await;
        for name in ["Plan", "Edited"] {
            save_note(&inbox.join(name).with_extension("pdf"), name);
            scan(&env.app);
            let job = env.finished().await;
            if name == "Edited" {
                env.app.save_page_edit(&job.id, 0, "Fixed.", false).unwrap();
            }
        }
        for (name, output) in [("Plan", "Plan.md"), ("Edited", "Edited-1.md")] {
            save_real_note(&inbox.join(name).with_extension("note"), name);
            assert!(scan(&env.app));
            let job = env.finished().await;
            assert_eq!(job.output.unwrap().path, inbox.join(output));
        }
    }

    #[tokio::test]
    async fn a_note_takes_the_place_of_its_queued_pdf() {
        let (env, inbox) = watching().await;
        env.app.stop_backend();
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        // A note that can't be read leaves the PDF's job alone.
        fs::write(inbox.join("Plan.note"), "another app's note").unwrap();
        let result = env.app.scan_watch_folder(Duration::ZERO);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(
            env.app.list_jobs().unwrap()[0].source,
            inbox.join("Plan.pdf")
        );

        save_real_note(&inbox.join("Plan.note"), "1");
        assert!(scan(&env.app));
        let jobs = env.app.list_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].source, inbox.join("Plan.note"));
    }

    #[tokio::test]
    async fn the_pdf_is_used_if_its_note_cannot_be_read() {
        let (mut env, inbox) = watching().await;
        save_real_note(&inbox.join("Plan.note"), "1");
        scan(&env.app);
        env.finished().await;
        // As after an update of the tablet that changes the format.
        fs::write(inbox.join("Plan.note"), "noteSN_FILE_VER_20990001").unwrap();
        save_note(&inbox.join("Plan.pdf"), "1");
        let result = env.app.scan_watch_folder(Duration::ZERO);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].0, inbox.join("Plan.note"));
        let job = env.finished().await;
        assert_eq!(job.source, inbox.join("Plan.pdf"));
        assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));
        assert!(!scan(&env.app), "reported once");
    }

    #[tokio::test]
    async fn notes_from_before_the_app_read_them_wait_for_a_change() {
        let (mut env, inbox) = watching().await;
        save_note(&inbox.join("Plan.pdf"), "1");
        scan(&env.app);
        env.finished().await;
        env.app
            .update_settings(|settings| settings.notes_seen = false)
            .unwrap();
        for name in ["Plan.note", "Other.note"] {
            save_real_note(&inbox.join(name), name);
        }
        set_modified(&inbox.join("Plan.note"), 1); // before the export
        save_note(&inbox.join("New.pdf"), "2");
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.source, inbox.join("New.pdf"));
        assert!(env.app.settings().notes_seen);
        assert!(!scan(&env.app));
        assert_eq!(env.app.count_unconverted(&inbox).unwrap(), 1); // Other.note

        save_real_note(&inbox.join("Plan.note"), "version 2");
        assert!(scan(&env.app));
        let job = env.finished().await;
        assert_eq!(job.source, inbox.join("Plan.note"));
        assert_eq!(job.output.unwrap().path, inbox.join("Plan.md"));

        // Choosing the folder again converts the rest.
        env.app.set_watch_folder(Some(inbox.clone()), true).unwrap();
        assert!(scan(&env.app));
        assert_eq!(env.finished().await.source, inbox.join("Other.note"));
        assert!(!scan(&env.app));
    }
}
