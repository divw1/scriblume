//! Gets notes from a writing tablet's built-in file server, which shows its files in a browser on
//! the same Wi-Fi. New and changed notes are copied to the watch folder, and the watch folder does
//! the rest. Nothing here is known to the OCR code.
//!
//! The server is undocumented. A folder's page holds its files as JSON in a line of script, and a
//! file or folder that's gone redirects to the home page. Only GET requests are sent, so nothing on
//! the tablet changes.
//!
//! `tablet.json` in the app data folder remembers which versions were seen, and where each note was
//! saved. A file in the watch folder is replaced only if its content came from the tablet's earlier
//! version of the same note. Any other file is kept.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{Local, NaiveDateTime};
use futures_util::StreamExt;
use reqwest::{Client, Response, StatusCode, Url, redirect};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::app::{App, Result, lock};
use crate::jobs::{JobError, write_atomic};
use crate::models::hex;
use crate::source::FileType;
use crate::watch::{WatchError, hash};

/// How often the tablet is checked. More often would drain its battery.
const SYNC_EVERY: Duration = Duration::from_secs(5 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A stalled connection fails after this long.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PORT: u16 = 8089;
/// The only folder that is synced. The others mostly hold books and exports.
const NOTES: &str = "/Note";
/// Far more than anyone has. Stops a listing that never ends.
const MAX_FOLDERS: usize = 5_000;
/// Hidden, so the watch folder skips it.
const PART: &str = ".scriblume-download.part";

#[derive(Debug, thiserror::Error)]
pub enum TabletError {
    #[error("\"{0}\" is not the address of a tablet on your own network")]
    Address(String),
    #[error("no answer from the tablet: {0}")]
    NoAnswer(reqwest::Error),
    #[error("what answers at {0} is not a tablet's file server")]
    NotATablet(String),
    #[error("{0} is no longer on the tablet")]
    Gone(String),
    #[error("only part of {name} came from the tablet: {got} of {size} bytes")]
    Incomplete { name: String, got: u64, size: u64 },
    #[error("only part of {name} came from the tablet: {source}")]
    BrokenOff {
        name: String,
        source: reqwest::Error,
    },
    #[error("the tablet needs a watch folder to copy its notes to")]
    NoWatchFolder,
    #[error("could not save the tablet's notes to {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} leads outside the watch folder, so no tablet notes are saved there")]
    Outside(PathBuf),
    #[error("{path} is not a valid record of the tablet: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Hash(#[from] WatchError),
    #[error(transparent)]
    Save(#[from] JobError),
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> TabletError {
    let path = path.to_owned();
    move |source| TabletError::Io { path, source }
}

// The file server

/// One version of a file on the tablet. The date is as the tablet gives it, to the minute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Version {
    date: String,
    size: u64,
}

impl Version {
    fn modified(&self) -> Option<SystemTime> {
        let date = NaiveDateTime::parse_from_str(&self.date, "%Y-%m-%d %H:%M").ok()?;
        Some(date.and_local_timezone(Local).earliest()?.into())
    }
}

#[derive(Debug)]
struct Note {
    /// Its place in the notes folder as the tablet names it, with `/` between folders.
    key: String,
    /// The same as a safe relative path on this computer.
    path: PathBuf,
    /// Already encoded by the tablet.
    uri: String,
    version: Version,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    file_list: Vec<Listed>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    name: String,
    uri: String,
    is_directory: bool,
    date: String,
    size: u64,
}

/// The files in a folder's page: the JSON in its line `const json = '…'`.
fn parse_listing(page: &str) -> Option<Vec<Listed>> {
    let (_, rest) = page.split_once("const json = '")?;
    let line = rest.lines().next()?.trim_end().trim_end_matches(';');
    let listing: Listing = serde_json::from_str(line.strip_suffix('\'')?).ok()?;
    Some(listing.file_list)
}

/// A file name from the tablet, made safe for every platform. `None` for names that are hidden, as
/// the watch folder skips those, or that could lead to another folder.
fn safe_name(name: &str) -> Option<String> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    let mut safe: String = name
        .chars()
        .map(|c| match c {
            '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows drops these.
    if safe.ends_with(['.', ' ']) {
        safe.pop();
        safe.push('_');
    }
    Some(safe)
}

/// The server's address as `http://ip:port`. Only addresses on a private network are accepted,
/// because the connection isn't encrypted.
fn parse_address(address: &str) -> Result<String, TabletError> {
    let invalid = || TabletError::Address(address.trim().to_owned());
    let typed = address.trim();
    let host = typed.strip_prefix("http://").unwrap_or(typed);
    let host = host.split('/').next().unwrap_or_default();
    let (ip, port) = match host.split_once(':') {
        Some((ip, port)) => (ip, port.parse().map_err(|_| invalid())?),
        None => (host, DEFAULT_PORT),
    };
    let ip: Ipv4Addr = ip.parse().map_err(|_| invalid())?;
    if !(ip.is_private() || ip.is_link_local() || ip.is_loopback()) {
        return Err(invalid());
    }
    Ok(format!("http://{ip}:{port}"))
}

struct Tablet {
    client: Client,
    address: String,
}

impl Tablet {
    fn new(address: &str) -> Result<Self, TabletError> {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            // Straight to the tablet, and nowhere else.
            .no_proxy()
            .redirect(redirect::Policy::none())
            .build()
            // Fails only if the TLS backend can't start; `Client::new` panics on that too.
            .expect("HTTP client");
        Ok(Self {
            client,
            address: parse_address(address)?,
        })
    }

    async fn get(&self, uri: &str) -> Result<Response, TabletError> {
        let url = Url::parse(&format!("{}{uri}", self.address))
            .map_err(|_| TabletError::NotATablet(self.address.clone()))?;
        let response = self.client.get(url).send().await;
        let response = response.map_err(TabletError::NoAnswer)?;
        if response.status() == StatusCode::OK {
            Ok(response)
        } else {
            Err(TabletError::Gone(uri.to_owned()))
        }
    }

    async fn list(&self, uri: &str) -> Result<Vec<Listed>, TabletError> {
        let page = self.get(uri).await?.text().await;
        parse_listing(&page.map_err(TabletError::NoAnswer)?)
            .ok_or_else(|| TabletError::NotATablet(self.address.clone()))
    }

    /// The notes in the notes folder and its subfolders. Fails if any folder can't be listed, so
    /// that a dropped connection can't pass for a tablet with fewer notes.
    async fn notes(&self) -> Result<Vec<Note>, TabletError> {
        let home = self.list("/").await.map_err(|e| match e {
            TabletError::Gone(_) => TabletError::NotATablet(self.address.clone()),
            e => e,
        })?;
        if !home.iter().any(|f| f.is_directory && f.uri == NOTES) {
            return Err(TabletError::NotATablet(self.address.clone()));
        }
        let mut notes = Vec::new();
        let mut folders = vec![(NOTES.to_owned(), String::new(), PathBuf::new())];
        let mut listed = 0;
        while let Some((folder, key, path)) = folders.pop() {
            listed += 1;
            if listed > MAX_FOLDERS {
                return Err(TabletError::NotATablet(self.address.clone()));
            }
            for file in self.list(&folder).await? {
                let inside = file.uri.strip_prefix(&folder);
                let (Some(name), true) = (
                    safe_name(&file.name),
                    inside.is_some_and(|rest| rest.starts_with('/')),
                ) else {
                    continue;
                };
                let key = format!("{key}{}", file.name);
                let path = path.join(name);
                if file.is_directory {
                    folders.push((file.uri, key + "/", path));
                } else if FileType::of(&path).is_some() {
                    notes.push(Note {
                        key,
                        path,
                        uri: file.uri,
                        version: Version {
                            date: file.date,
                            size: file.size,
                        },
                    });
                }
            }
        }
        Ok(notes)
    }

    /// Downloads a note to `part`, with the tablet's date, and returns its SHA-256.
    async fn download(&self, note: &Note, part: &Path) -> Result<String, TabletError> {
        let mut body = self.get(&note.uri).await?.bytes_stream();
        let mut file = tokio::fs::File::create(part)
            .await
            .map_err(io_error(part))?;
        let (mut sha256, mut got) = (Sha256::new(), 0);
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|source| TabletError::BrokenOff {
                name: note.key.clone(),
                source,
            })?;
            got += chunk.len() as u64;
            if got > note.version.size {
                break;
            }
            sha256.update(&chunk);
            file.write_all(&chunk).await.map_err(io_error(part))?;
        }
        file.flush().await.map_err(io_error(part))?;
        if got != note.version.size {
            // Or it was changed since the listing. Either way the next check gets it.
            return Err(TabletError::Incomplete {
                name: note.key.clone(),
                got,
                size: note.version.size,
            });
        }
        // The watch folder converts the most recent notes first. Without a date it's just later.
        if let Some(modified) = note.version.modified() {
            let _ = file.into_std().await.set_modified(modified);
        }
        Ok(hex(&sha256.finalize()))
    }
}

// The record

/// A note as the sync left it in the watch folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    path: PathBuf,
    sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    version: Version,
    /// `None` if there is no copy to replace: the user didn't want the notes that were on the tablet
    /// already, or the note is gone from the tablet and its copy is the user's now.
    saved: Option<Saved>,
}

impl Seen {
    fn is_saved_in(&self, dir: &Path) -> bool {
        let saved = self.saved.as_ref();
        saved.is_some_and(|saved| saved.path.starts_with(dir))
    }
}

type Record = BTreeMap<String, Seen>;

fn load_record(path: &Path) -> Result<Record, TabletError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|source| TabletError::Parse {
            path: path.to_owned(),
            source,
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Record::new()),
        Err(e) => Err(io_error(path)(e)),
    }
}

fn save_record(path: &Path, record: &Record) -> Result<(), TabletError> {
    let json = serde_json::to_vec_pretty(record).expect("paths in the record are Unicode");
    Ok(write_atomic(path, &json)?)
}

// Saving

/// Moves the downloaded `part` into the watch folder `dir`. It replaces the note's earlier copy if
/// that is still as the sync left it. Any other file is kept: if its content is the same it counts
/// as the copy, and otherwise the note gets another name.
fn place(
    part: &Path,
    sha256: String,
    dir: &Path,
    note: &Note,
    earlier: Option<&Saved>,
) -> Result<Saved, TabletError> {
    let natural = dir.join(&note.path);
    let folder = natural.parent().unwrap_or(dir);
    // Before creating anything, as a link may lead elsewhere.
    let real = |path: &Path| fs::canonicalize(path).map_err(io_error(path));
    let existing = folder.ancestors().find(|path| path.exists());
    if !real(existing.unwrap_or(dir))?.starts_with(real(dir)?) {
        return Err(TabletError::Outside(folder.to_owned()));
    }
    fs::create_dir_all(folder).map_err(io_error(folder))?;
    let save = |path: PathBuf| {
        fs::rename(part, &path).map_err(io_error(&path))?;
        Ok(Saved {
            path,
            sha256: sha256.clone(),
        })
    };

    if let Some(earlier) = earlier
        && earlier.path.parent() == Some(folder)
        && is_file(&earlier.path)
        && hash(&earlier.path)? == earlier.sha256
    {
        return save(earlier.path.clone());
    }
    let stem = natural.file_stem().unwrap_or_default().to_string_lossy();
    let extension = natural.extension().unwrap_or_default().to_string_lossy();
    let mut path = natural.clone();
    let mut copy = 1;
    loop {
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return save(path),
            Err(e) => return Err(io_error(&path)(e)),
            Ok(_) if is_file(&path) && hash(&path)? == sha256 => {
                fs::remove_file(part).map_err(io_error(part))?;
                return Ok(Saved { path, sha256 });
            }
            Ok(_) => {}
        }
        let suffix = match copy {
            1 => "(tablet)".to_owned(),
            n => format!("(tablet {n})"),
        };
        path = natural.with_file_name(format!("{stem} {suffix}.{extension}"));
        copy += 1;
    }
}

/// Finds the notes that were renamed or moved on the tablet: new ones with the date and size of one
/// that is gone. Their copies move along, unless the user changed those. The copies of the other notes
/// that are gone are the user's from now on, so a new note of the same name can't replace them.
/// Returns whether a copy was moved.
fn follow_moves(record: &mut Record, notes: &[Note], dir: &Path) -> Result<bool, TabletError> {
    let listed: HashSet<&str> = notes.iter().map(|note| note.key.as_str()).collect();
    let mut moved = false;
    for note in notes.iter().filter(|n| !n.version.date.is_empty()) {
        if record.contains_key(&note.key) {
            continue;
        }
        let name = |key: &str| key.rsplit('/').next().map(str::to_owned);
        let mut gone: Vec<&String> = record
            .iter()
            .filter(|(key, seen)| !listed.contains(key.as_str()) && seen.version == note.version)
            .map(|(key, _)| key)
            .collect();
        if gone.len() > 1 {
            gone.retain(|key| name(key) == name(&note.key)); // its folder was renamed
        }
        let [old] = gone[..] else { continue };
        let old = old.clone();
        let mut seen = record[&old].clone();
        if seen.is_saved_in(dir)
            && let Some(saved) = &mut seen.saved
            && is_file(&saved.path)
            && hash(&saved.path)? == saved.sha256
        {
            *saved = move_copy(saved, dir, note)?;
            moved = true;
        }
        record.remove(&old);
        record.insert(note.key.clone(), seen);
    }
    for (key, seen) in record {
        if !listed.contains(key.as_str()) {
            seen.saved = None;
        }
    }
    Ok(moved)
}

fn move_copy(saved: &Saved, dir: &Path, note: &Note) -> Result<Saved, TabletError> {
    let path = dir.join(&note.path);
    // The same file under a name that differs only in case, which `place` would take for a double.
    let real = |path: &Path| fs::canonicalize(path).ok();
    if real(&path).is_some_and(|there| Some(there) == real(&saved.path)) {
        fs::rename(&saved.path, &path).map_err(io_error(&path))?;
        return Ok(Saved {
            path,
            sha256: saved.sha256.clone(),
        });
    }
    place(&saved.path, saved.sha256.clone(), dir, note, None)
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

// The app

/// A tablet that answered.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    /// The complete address.
    pub address: String,
    pub notes: usize,
    /// How many of those the app doesn't know yet, to ask whether to convert them.
    pub ask_about: usize,
}

/// The result of a check of the tablet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Sync {
    /// When it ended, in milliseconds since 1970.
    pub at_ms: i64,
    /// How many notes were copied.
    pub copied: usize,
    pub errors: Vec<String>,
}

impl App {
    /// Looks for a tablet at `address`, for "Test connection". Changes nothing.
    pub async fn test_tablet(&self, address: &str) -> Result<Found> {
        let tablet = Tablet::new(address)?;
        let notes = tablet.notes().await?;
        // A damaged record counts as empty, as it does in `set_tablet`.
        let mut record = load_record(&self.tablet_record).unwrap_or_default();
        self.forget_choices(&mut record);
        let unknown = notes.iter().filter(|n| !record.contains_key(&n.key));
        Ok(Found {
            address: tablet.address,
            notes: notes.len(),
            ask_about: unknown.count(),
        })
    }

    /// Copies notes from the tablet at `address` from now on, or stops if `None`. The notes already
    /// there are copied too if `convert_existing` is set, and otherwise only once they change.
    pub async fn set_tablet(&self, address: Option<&str>, convert_existing: bool) -> Result<()> {
        let Some(address) = address else {
            // First, so that a running check stops at the next note.
            self.update_settings(|settings| settings.tablet = None)?;
            let _syncing = self.syncing.lock().await;
            *lock(&self.last_sync) = None;
            return Ok(());
        };
        if self.settings().watch_dir.is_none() {
            return Err(TabletError::NoWatchFolder.into());
        }
        let _syncing = self.syncing.lock().await;
        let tablet = Tablet::new(address)?;
        let notes = tablet.notes().await?;
        let mut record = self.record_or_empty()?;
        self.forget_choices(&mut record);
        if !convert_existing {
            for note in notes {
                record.entry(note.key).or_insert(Seen {
                    version: note.version,
                    saved: None,
                });
            }
        }
        save_record(&self.tablet_record, &record)?;
        self.update_settings(|settings| settings.tablet = Some(tablet.address))?;
        self.sync_wake.notify_one();
        Ok(())
    }

    /// Unless the sync is on, keeps only the notes with a copy in the watch folder. The user is asked
    /// about the others again, also after choosing another folder.
    fn forget_choices(&self, record: &mut Record) {
        let settings = self.settings();
        if settings.tablet.is_none() {
            let dir = settings.watch_dir.unwrap_or_default();
            record.retain(|_, seen| seen.is_saved_in(&dir));
        }
    }

    /// The record, or an empty one if it's damaged. A copy of that is kept as `tablet.json.bad`. Only
    /// for when the user says what to do with the notes on the tablet: a check would copy them all.
    fn record_or_empty(&self) -> Result<Record> {
        match load_record(&self.tablet_record) {
            Err(TabletError::Parse { path, .. }) => {
                fs::rename(&path, path.with_extension("json.bad")).map_err(io_error(&path))?;
                Ok(Record::new())
            }
            loaded => Ok(loaded?),
        }
    }

    /// The last check since the app started or the sync was turned on.
    pub fn last_sync(&self) -> Option<Sync> {
        lock(&self.last_sync).clone()
    }

    /// Copies the new and changed notes to the watch folder. `None` if the sync is off or has no
    /// folder to copy to.
    pub async fn sync_tablet(&self) -> Option<Sync> {
        let _syncing = self.syncing.lock().await;
        let settings = self.settings();
        let (address, dir) = (settings.tablet?, settings.watch_dir?);
        let mut sync = Sync::default();
        if let Err(e) = self.copy_notes(&address, &dir, &mut sync).await {
            sync.errors.push(e.to_string());
        }
        if sync.copied > 0 {
            let _ = self.wake.send(());
        }
        sync.at_ms = Local::now().timestamp_millis();
        *lock(&self.last_sync) = Some(sync.clone());
        Some(sync)
    }

    async fn copy_notes(&self, address: &str, dir: &Path, sync: &mut Sync) -> Result<()> {
        // Not created if it's missing: it may be on a disk that isn't connected.
        fs::read_dir(dir).map_err(io_error(dir))?;
        let tablet = Tablet::new(address)?;
        let mut record = load_record(&self.tablet_record)?;
        let mut notes = tablet.notes().await?;
        let known = record.clone();
        let moved = follow_moves(&mut record, &notes, dir);
        if record != known {
            save_record(&self.tablet_record, &record)?;
        }
        if moved? {
            let _ = self.wake.send(());
        }
        notes.retain(|note| {
            let seen = record.get(&note.key);
            seen.is_none_or(|seen| seen.version != note.version)
        });
        notes.sort_by(|a, b| b.version.date.cmp(&a.version.date));

        let part = dir.join(PART);
        for note in notes {
            let settings = self.settings();
            if settings.tablet.as_deref() != Some(address)
                || settings.watch_dir.as_deref() != Some(dir)
            {
                break; // changed meanwhile
            }
            let earlier = record.get(&note.key).and_then(|seen| seen.saved.clone());
            let saved = match copy_note(&tablet, &note, dir, &part, earlier).await {
                Ok(saved) => saved,
                Err(e) => {
                    let _ = fs::remove_file(&part);
                    if matches!(&e, TabletError::NoAnswer(e) if e.is_connect()) {
                        return Err(e.into()); // the others would wait for the same
                    }
                    sync.errors.push(e.to_string());
                    continue;
                }
            };
            sync.copied += 1;
            let seen = Seen {
                version: note.version,
                saved: Some(saved),
            };
            record.insert(note.key, seen);
            save_record(&self.tablet_record, &record)?;
        }
        Ok(())
    }

    /// Checks the tablet every 5 minutes, for as long as the app runs. `report` gets the result
    /// of each, and whether its errors differ from those of the one before.
    pub async fn sync_regularly(&self, report: impl Fn(&Sync, bool)) {
        let mut last_errors = Vec::new();
        loop {
            if let Some(sync) = self.sync_tablet().await {
                report(&sync, sync.errors != last_errors);
                last_errors = sync.errors;
            }
            let _ = tokio::time::timeout(SYNC_EVERY, self.sync_wake.notified()).await;
        }
    }
}

async fn copy_note(
    tablet: &Tablet,
    note: &Note,
    dir: &Path,
    part: &Path,
    earlier: Option<Saved>,
) -> Result<Saved, TabletError> {
    let sha256 = tablet.download(note, part).await?;
    place(part, sha256, dir, note, earlier.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{Env, ollama};
    use crate::note::tests::with_pages;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn page(files: serde_json::Value) -> ResponseTemplate {
        let json = json!({ "deviceName": "Tablet", "fileList": files }).to_string();
        let json = json.replace('\'', "\\u0027"); // as the tablet does
        let html = format!("<script>\n    const json = '{json}'\n    const x = 'y'\n</script>");
        ResponseTemplate::new(200).set_body_raw(html, "text/html; charset=UTF-8")
    }

    fn entry(uri: &str, date: &str, size: Option<usize>) -> serde_json::Value {
        let name = uri.rsplit('/').next().unwrap();
        let name = name.replace('+', " ").replace("%27", "'");
        json!({
            "name": name, "uri": uri, "date": date, "extension": "",
            "isDirectory": size.is_none(), "size": size.unwrap_or(0),
        })
    }

    const DAY_1: &str = "2026-12-01 09:30";
    const DAY_2: &str = "2026-12-02 09:30";

    /// A simulated tablet with these files, given by address, date and pages.
    async fn serve(server: &MockServer, files: &[(&str, &str, &str)]) {
        server.reset().await;
        let get = |uri: &str| Mock::given(method("GET")).and(path(uri.to_owned()));
        let mut folders: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
        folders.insert("/Note".into(), vec![]);
        for (uri, date, pages) in files {
            let bytes = with_pages(pages);
            let (folder, _) = uri.rsplit_once('/').unwrap();
            let listed = entry(uri, date, Some(bytes.len()));
            folders.entry(folder.into()).or_default().push(listed);
            if folder != "/Note" {
                let folder = entry(folder, date, None);
                let top = folders.get_mut("/Note").unwrap();
                if !top.contains(&folder) {
                    top.push(folder);
                }
            }
            let response = ResponseTemplate::new(200).set_body_bytes(bytes);
            get(uri).respond_with(response).mount(server).await;
        }
        let home = json!([entry("/Document", DAY_1, None), entry("/Note", DAY_1, None)]);
        get("/").respond_with(page(home)).mount(server).await;
        for (folder, files) in folders {
            let response = page(files.into());
            get(&folder).respond_with(response).mount(server).await;
        }
        let gone = ResponseTemplate::new(301).insert_header("Location", "/");
        Mock::given(method("GET"))
            .respond_with(gone)
            .with_priority(200)
            .mount(server)
            .await;
    }

    /// An app that watches an empty folder, and a tablet. No model runs.
    async fn setup() -> (Env, MockServer, PathBuf) {
        let env = Env::new("Text.").await;
        let inbox = env.dir.path().join("inbox");
        fs::create_dir(&inbox).unwrap();
        env.app.set_watch_folder(Some(inbox.clone()), true).unwrap();
        (env, MockServer::start().await, inbox)
    }

    async fn sync(app: &App) -> usize {
        let sync = app.sync_tablet().await.unwrap();
        assert!(sync.errors.is_empty(), "{:?}", sync.errors);
        sync.copied
    }

    /// The files in `dir` and its subfolders, hidden ones included.
    fn files_in(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            if path.is_dir() {
                found.extend(files_in(&path).iter().map(|file| format!("{name}/{file}")));
            } else {
                found.push(name);
            }
        }
        found.sort();
        found
    }

    async fn requested(server: &MockServer, uri: &str) -> bool {
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        requests.iter().any(|r| r.url.path() == uri)
    }

    #[test]
    fn addresses() {
        for (typed, address) in [
            ("192.168.1.20", "http://192.168.1.20:8089"),
            (" http://10.0.0.5:9000/Note ", "http://10.0.0.5:9000"),
            ("172.16.1.1:80", "http://172.16.1.1:80"),
        ] {
            assert_eq!(parse_address(typed).unwrap(), address);
        }
        for typed in [
            "",
            "8.8.8.8",
            "example.com",
            "https://192.168.1.20",
            "192.168.1.20:x",
            "user@192.168.1.20",
        ] {
            assert!(parse_address(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn names_cannot_leave_their_folder() {
        for name in ["", ".", "..", "../a.note", "/etc/a.note", ".hidden.note"] {
            assert_eq!(safe_name(name), None, "{name}");
        }
        assert_eq!(safe_name("Tést café.note").unwrap(), "Tést café.note");
        assert_eq!(safe_name("..\\a: b?.note"), None);
        assert_eq!(safe_name("C:\\a?.note").unwrap(), "C__a_.note");
        assert_eq!(safe_name("Plans.").unwrap(), "Plans_");
    }

    #[tokio::test]
    async fn new_and_changed_notes_are_copied_with_their_folders() {
        let (env, tablet, inbox) = setup().await;
        let plan = "/Note/Work/The+plan%27s+start.note";
        serve(&tablet, &[("/Note/a.note", DAY_1, "a"), (plan, DAY_1, "p")]).await;
        let found = env.app.test_tablet(&tablet.uri()).await.unwrap();
        assert_eq!((found.notes, found.ask_about), (2, 2));
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 2);
        assert_eq!(files_in(&inbox), ["Work/The plan's start.note", "a.note"]);
        assert_eq!(fs::read(inbox.join("a.note")).unwrap(), with_pages("a"));
        let date = |date: &str| Version {
            date: date.into(),
            size: 0,
        };
        let modified = fs::metadata(inbox.join("a.note")).unwrap().modified();
        assert_eq!(modified.ok(), date(DAY_1).modified());

        assert_eq!(sync(&env.app).await, 0);
        serve(
            &tablet,
            &[("/Note/a.note", DAY_2, "ab"), (plan, DAY_1, "p")],
        )
        .await;
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(fs::read(inbox.join("a.note")).unwrap(), with_pages("ab"));
        assert!(!requested(&tablet, plan).await);
        assert!(!requested(&tablet, "/Document").await);

        // Gone from the tablet, but not from here.
        serve(&tablet, &[]).await;
        assert_eq!(sync(&env.app).await, 0);
        assert_eq!(files_in(&inbox).len(), 2);
    }

    #[tokio::test]
    async fn existing_notes_are_left_until_they_change() {
        let (env, tablet, inbox) = setup().await;
        let old = ("/Note/old.note", DAY_1, "o");
        serve(&tablet, &[old, ("/Note/b.note", DAY_1, "b")]).await;
        let address = tablet.uri();
        env.app.set_tablet(Some(&address), false).await.unwrap();
        assert_eq!(sync(&env.app).await, 0);
        serve(&tablet, &[old, ("/Note/b.note", DAY_2, "bc")]).await;
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(files_in(&inbox), ["b.note"]);
        // A new address for the same tablet asks nothing.
        assert_eq!(env.app.test_tablet(&address).await.unwrap().ask_about, 0);

        env.app.set_tablet(None, false).await.unwrap();
        assert_eq!(env.app.sync_tablet().await, None);
        let found = env.app.test_tablet(&address).await.unwrap();
        assert_eq!((found.notes, found.ask_about), (2, 1), "asks again");
        env.app.set_tablet(Some(&address), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(files_in(&inbox), ["b.note", "old.note"]);
    }

    #[tokio::test]
    async fn other_files_in_the_watch_folder_are_kept() {
        let (env, tablet, inbox) = setup().await;
        fs::write(inbox.join("mine.note"), "mine").unwrap();
        fs::write(inbox.join("same.note"), with_pages("s")).unwrap();
        let serve = async |date, pages| {
            let mine = ("/Note/mine.note", date, pages);
            serve(&tablet, &[mine, ("/Note/same.note", date, pages)]).await;
        };
        serve(DAY_1, "s").await;
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        sync(&env.app).await;
        let all = ["mine (tablet).note", "mine.note", "same.note"];
        assert_eq!(files_in(&inbox), all);

        // The next version replaces the sync's own copies.
        serve(DAY_2, "st").await;
        sync(&env.app).await;
        assert_eq!(files_in(&inbox), all);
        assert_eq!(
            fs::read(inbox.join("mine (tablet).note")).unwrap(),
            with_pages("st")
        );

        // But not once the user has changed them.
        fs::write(inbox.join("same.note"), "changed").unwrap();
        serve("2026-12-03 09:30", "stu").await;
        sync(&env.app).await;
        assert_eq!(fs::read(inbox.join("mine.note")).unwrap(), b"mine");
        assert_eq!(fs::read(inbox.join("same.note")).unwrap(), b"changed");
        assert!(inbox.join("same (tablet).note").exists());
    }

    #[tokio::test]
    async fn incomplete_notes_are_not_saved_and_tried_again() {
        let (env, tablet, inbox) = setup().await;
        let (a, b) = (("/Note/a.note", DAY_1, "a"), ("/Note/b.note", DAY_1, "b"));
        serve(&tablet, &[a, b]).await;
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        Mock::given(path("/Note/a.note"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes("part"))
            .with_priority(1)
            .mount(&tablet)
            .await;
        let result = env.app.sync_tablet().await.unwrap();
        assert_eq!((result.copied, result.errors.len()), (1, 1));
        assert_eq!(env.app.last_sync(), Some(result));
        assert_eq!(files_in(&inbox), ["b.note"]);
        serve(&tablet, &[a, b]).await;
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(files_in(&inbox), ["a.note", "b.note"]);
    }

    #[tokio::test]
    async fn a_partial_listing_is_an_error() {
        let (env, tablet, inbox) = setup().await;
        serve(
            &tablet,
            &[
                ("/Note/a.note", DAY_1, "a"),
                ("/Note/Work/b.note", DAY_1, "b"),
            ],
        )
        .await;
        Mock::given(path("/Note/Work"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&tablet)
            .await;
        let turned_on = env.app.set_tablet(Some(&tablet.uri()), false).await;
        assert!(turned_on.is_err());
        assert_eq!(env.app.settings().tablet, None);
        assert!(!env.app.tablet_record.exists());
        assert!(files_in(&inbox).is_empty());
    }

    #[tokio::test]
    async fn only_a_tablet_is_accepted_and_redirects_are_not_followed() {
        let (env, server, _) = setup().await;
        let other = MockServer::start().await;
        serve(&other, &[]).await;
        let redirect = ResponseTemplate::new(302).insert_header("Location", other.uri());
        for response in [ResponseTemplate::new(200).set_body_string("Hi"), redirect] {
            server.reset().await;
            Mock::given(path("/"))
                .respond_with(response)
                .mount(&server)
                .await;
            let result = env.app.test_tablet(&server.uri()).await.unwrap_err();
            assert!(result.to_string().contains("not a tablet"), "{result}");
        }
        assert!(!requested(&other, "/").await);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap().to_string();
        drop(closed);
        let result = env.app.set_tablet(Some(&address), true).await.unwrap_err();
        assert!(result.to_string().contains("no answer"), "{result}");
        env.app.set_watch_folder(None, false).unwrap();
        let result = env.app.set_tablet(Some(&address), true).await.unwrap_err();
        assert!(result.to_string().contains("watch folder"), "{result}");
    }

    #[tokio::test]
    async fn listed_files_outside_their_folder_are_skipped() {
        let (env, tablet, _) = setup().await;
        let home = json!([entry("/Note", DAY_1, None)]);
        let mut escape = entry("/Note/a.note", DAY_1, Some(1));
        escape["name"] = "../a.note".into();
        let files = json!([
            escape,
            entry("/Document/b.note", DAY_1, Some(1)),
            entry("/Note", DAY_1, None),
            entry("/Note/notes.txt", DAY_1, Some(1)),
        ]);
        for (uri, files) in [("/", home), ("/Note", files)] {
            Mock::given(path(uri))
                .respond_with(page(files))
                .mount(&tablet)
                .await;
        }
        assert_eq!(env.app.test_tablet(&tablet.uri()).await.unwrap().notes, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_watch_folder_is_not_followed() {
        let (env, tablet, inbox) = setup().await;
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), inbox.join("Work")).unwrap();
        serve(&tablet, &[("/Note/Work/a.note", DAY_1, "a")]).await;
        let deeper = tablet_note("Work/2026/b.note");
        let part = env.dir.path().join("part");
        assert!(place(&part, String::new(), &inbox, &deeper, None).is_err());
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        assert_eq!(env.app.sync_tablet().await.unwrap().errors.len(), 1);
        assert!(files_in(outside.path()).is_empty());
    }

    fn tablet_note(key: &str) -> Note {
        Note {
            key: key.into(),
            path: key.into(),
            uri: String::new(),
            version: Version {
                date: DAY_1.into(),
                size: 1,
            },
        }
    }

    #[tokio::test]
    async fn renamed_notes_are_moved_and_not_copied_again() {
        let (env, tablet, inbox) = setup().await;
        let old = ("/Note/Work/old.note", DAY_1, "o");
        serve(&tablet, &[old]).await;
        env.app
            .set_tablet(Some(&tablet.uri()), false)
            .await
            .unwrap();
        serve(
            &tablet,
            &[
                old,
                ("/Note/a.note", DAY_2, "ab"),
                ("/Note/b.note", DAY_1, "b"),
            ],
        )
        .await;
        assert_eq!(sync(&env.app).await, 2);
        fs::write(inbox.join("b.note"), "changed").unwrap();

        let old = ("/Note/Work+2026/old.note", DAY_1, "o");
        let files = [
            old,
            ("/Note/Work+2026/Plan.note", DAY_2, "ab"),
            ("/Note/c.note", DAY_1, "b"),
        ];
        serve(&tablet, &files).await;
        // The date and size are the same for two of them, so the name decides.
        assert_eq!(with_pages("o").len(), with_pages("b").len());
        assert_eq!(sync(&env.app).await, 1);
        let found = files_in(&inbox);
        assert_eq!(found, ["Work 2026/Plan.note", "b.note", "c.note"]);
        assert_eq!(fs::read(inbox.join("b.note")).unwrap(), b"changed");

        // Only in case, which most macOS and Windows disks take for the same file.
        serve(&tablet, &[old, ("/Note/Work+2026/plan.note", DAY_2, "ab")]).await;
        assert_eq!(sync(&env.app).await, 0);
        let copy = fs::read(inbox.join("Work 2026/plan.note")).unwrap();
        assert_eq!(copy, with_pages("ab"));
        assert!(files_in(&inbox).contains(&"Work 2026/plan.note".to_owned()));
    }

    #[tokio::test]
    async fn a_new_note_does_not_replace_the_copy_of_a_deleted_one() {
        let (env, tablet, inbox) = setup().await;
        serve(&tablet, &[("/Note/a.note", DAY_1, "a")]).await;
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 1);
        serve(&tablet, &[]).await;
        assert_eq!(sync(&env.app).await, 0);
        serve(&tablet, &[("/Note/a.note", DAY_2, "xyz")]).await;
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(files_in(&inbox), ["a (tablet).note", "a.note"]);
        assert_eq!(fs::read(inbox.join("a.note")).unwrap(), with_pages("a"));
    }

    #[tokio::test]
    async fn a_new_watch_folder_or_tablet_asks_again() {
        let (env, tablet, _) = setup().await;
        serve(&tablet, &[("/Note/a.note", DAY_1, "a")]).await;
        let address = tablet.uri();
        env.app.set_tablet(Some(&address), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 1);
        let ask_about = async || env.app.test_tablet(&address).await.unwrap().ask_about;
        env.app.set_tablet(None, false).await.unwrap();
        assert_eq!(ask_about().await, 0);
        let other = env.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        env.app.set_watch_folder(Some(other.clone()), true).unwrap();
        assert_eq!(ask_about().await, 1);
        env.app.set_tablet(Some(&address), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 1);
        assert_eq!(files_in(&other), ["a.note"]);

        serve(
            &tablet,
            &[("/Note/x.note", DAY_1, "x"), ("/Note/y.note", DAY_2, "y")],
        )
        .await;
        assert_eq!(ask_about().await, 2, "while the sync is on");
    }

    /// The first bytes of a note, and then the connection closes.
    #[tokio::test]
    async fn a_download_that_breaks_off_is_not_a_missing_tablet() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await;
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart";
            stream.write_all(answer).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let mut note = tablet_note("a.note");
        note.uri = "/Note/a.note".into();
        note.version.size = 100;
        let tablet = Tablet::new(&address).unwrap();
        let result = tablet.download(&note, &dir.path().join("part")).await;
        assert!(matches!(result, Err(TabletError::BrokenOff { .. })));
    }

    #[tokio::test]
    async fn a_missing_watch_folder_is_not_created() {
        let (env, tablet, inbox) = setup().await;
        serve(&tablet, &[("/Note/a.note", DAY_1, "a")]).await;
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        fs::remove_dir(&inbox).unwrap();
        assert_eq!(env.app.sync_tablet().await.unwrap().errors.len(), 1);
        assert!(!inbox.exists());
    }

    #[tokio::test]
    async fn a_damaged_record_copies_nothing_until_the_user_chooses_again() {
        let (env, tablet, inbox) = setup().await;
        serve(&tablet, &[("/Note/a.note", DAY_1, "a")]).await;
        env.app
            .set_tablet(Some(&tablet.uri()), false)
            .await
            .unwrap();
        fs::write(&env.app.tablet_record, "{not json").unwrap();
        assert_eq!(env.app.sync_tablet().await.unwrap().errors.len(), 1);
        env.app.set_tablet(None, false).await.unwrap();
        env.app
            .set_tablet(Some(&tablet.uri()), false)
            .await
            .unwrap();
        assert_eq!(sync(&env.app).await, 0);
        assert!(files_in(&inbox).is_empty());
    }

    #[tokio::test]
    async fn copied_notes_are_converted_most_recent_first() {
        let (mut env, tablet, inbox) = setup().await;
        let files = [
            ("/Note/a.note", DAY_1, "a"),
            ("/Note/b.note", "2026-12-03 09:30", "b"),
            ("/Note/c.note", DAY_2, "c"),
        ];
        serve(&tablet, &files).await;
        env.app.set_tablet(Some(&tablet.uri()), true).await.unwrap();
        assert_eq!(sync(&env.app).await, 3);
        env.app.self_test(ollama()).await.unwrap();
        env.app.scan_watch_folder(Duration::ZERO);
        for name in ["b.note", "c.note", "a.note"] {
            assert_eq!(env.finished().await.source, inbox.join(name));
        }
    }
}
