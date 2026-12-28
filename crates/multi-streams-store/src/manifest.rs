//! The unfinished downloads: `downloads/<id>/manifest.json`, one for each.

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::{FileIdentity, SavedFile};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::progress::{SavedBlocks, SavedPlan};
use multi_streams_types::protocol::Direction;
use multi_streams_types::state::{
    BrowserContext, Details, DownloadInfo, DownloadKind, DownloadStatus, StartRequest, StartSource,
    UnixMillis,
};
use serde_json::{Value, json};

use crate::disk::{
    Disk, MANIFEST_TRIES, TRIES, is_temporary, move_to_free, refuse_link, replace_file, retry,
};
use crate::json::{Fields, Object, count, put};
use crate::json_file::{Contents, Limits, read_json};
use crate::progress;
use crate::secret::SecretStore;
use crate::uploads::{FoundUpload, HASHES, PLAN, STATES, STOPPED, UPLOAD_VERSION};
use crate::{browser, links, record, request};

/// The version written here for a download; an upload has [`UPLOAD_VERSION`]. The original's last was 7 (see [`crate::OldDownloads`]).
const VERSION: u64 = 8;

const MANIFEST: &str = "manifest.json";
/// What a manifest becomes when its download is removed, so that a crash halfway through deleting
/// its folder can't bring it back.
const REMOVED: &str = "manifest.removed";
/// More than any .torrent or .nzb can honestly be.
pub(crate) const LARGEST_SOURCE: u64 = 512 * 1024 * 1024;

/// One unfinished download as saved.
#[derive(Clone, PartialEq)]
pub struct Manifest {
    pub saved_at: UnixMillis,
    /// Its speed and time left aren't saved, and come back as none.
    pub info: DownloadInfo,
    pub details: Details,
    /// How many blocks, pieces or articles it is in.
    pub units: u64,
    pub progress: SavedBlocks,
    /// An NZB's articles the server didn't have, by index.
    pub missing: Vec<u64>,
    /// The file, or folder of files, it is downloading into.
    pub partial_path: PathBuf,
    /// Which file is at [`Self::partial_path`]: another that has taken the name isn't the
    /// download's to write to or delete. `None` until that is known, and for a folder.
    pub partial: Option<FileIdentity>,
    /// For a folder of files, which of them are the download's: what its `saved_files` gave. Empty
    /// for a single file, and for every download of the original's, which didn't save it: an import
    /// has to take the files that are there to be the download's.
    pub files: Vec<SavedFile>,
    /// Set just before the finished file gets its final name.
    pub publication: Option<Publication>,
    /// Its sign-in is written sealed, or left out if that fails. So is what is secret in its links.
    pub request: StartRequest,
    /// Trackers the user added to a torrent.
    pub custom_trackers: Vec<String>,
}

/// The id alone, as the links in it can hold passwords and keys.
impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Manifest")
            .field("id", &self.info.id)
            .field("kind", &self.details.kind())
            .finish_non_exhaustive()
    }
}

/// Where a finished download is being moved to.
#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub path: PathBuf,
    /// Which file it is, to know it by once it has that name.
    pub identity: Option<SavedIdentity>,
}

/// Which file it was, as saved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SavedIdentity {
    Exact(FileIdentity),
    /// As the original saved it: as JavaScript numbers, which round a large file id.
    Rounded {
        dev: f64,
        ino: f64,
    },
}

impl SavedIdentity {
    /// Whether it may be this file. For a rounded one, see [`FileIdentity::matches_original`]:
    /// never delete anything because of it.
    pub fn matches(self, file: &FileIdentity) -> bool {
        match self {
            Self::Exact(own) => own == *file,
            Self::Rounded { dev, ino } => file.matches_original(dev, ino),
        }
    }
}

impl Manifest {
    /// How it was cut up, for laying out its blocks again. Whether it adds up is still to check.
    pub fn plan(&self) -> SavedPlan {
        SavedPlan {
            total_bytes: self.info.total_bytes,
            unit_bytes: match &self.details {
                Details::Http(http) => http.block_size,
                Details::Telegram(telegram) => telegram.block_size,
                Details::Torrent(torrent) => torrent.piece_length.into(),
                Details::Nzb(_) | Details::Upload(_) => 0,
            },
            units: self.units,
        }
    }

    fn browser(&self) -> Option<&BrowserContext> {
        match &self.request.source {
            // A finished download asks the server for nothing more.
            StartSource::Http(http)
                if !matches!(self.info.status, DownloadStatus::Completed { .. }) =>
            {
                http.browser.as_ref()
            }
            _ => None,
        }
    }

    /// Fails for one that [`Self::read`] would refuse, or read as less than it is: a download that
    /// can't be saved must say so while it runs, not be gone at the next launch.
    fn write(&self, secrets: &dyn SecretStore) -> Result<Written, Error> {
        let refused = |why: &str| {
            let why = format!("This download can’t be saved: {why}");
            Err(Error::new(ErrorKind::InvalidRequest, why))
        };
        if request::kind(&self.request.source) != self.details.kind() {
            return Err(Error::other("The download’s request is of another kind"));
        }
        record::check_sizes(&self.info)?;
        let mut object = Object::new();
        let out = &mut object;
        put(out, "version", Some(VERSION));
        put(
            out,
            "state",
            Some(record::write(&self.info, &self.details)?),
        );
        put(out, "units", Some(self.units));
        if !self.missing.is_empty() {
            put(out, "missing", Some(self.missing.clone()));
        }
        put(
            out,
            "partialPath",
            Some(crate::json::path_text(&self.partial_path)?),
        );
        if !self.files.is_empty() {
            let files = self.files.iter().map(write_file);
            put(out, "partialFiles", Some(files.collect::<Value>()));
        }
        if let Some(publication) = &self.publication {
            let path = crate::json::path_text(&publication.path)?;
            put(out, "publicationPath", Some(path));
            put(
                out,
                "publicationIdentity",
                publication.identity.map(write_identity),
            );
        }
        if let Some(partial) = &self.partial {
            put(
                out,
                "partialIdentity",
                Some(write_file(&SavedFile::Known(*partial))),
            );
        }
        put(out, "request", Some(request::write(&self.request)?));
        let sign_in = self.browser().map(browser::write);
        let progress = progress::write(&self.progress);
        let print = print_of([
            Value::from(out.clone()).to_string().as_str(),
            sign_in.as_ref().map_or("", |text| text.reveal()),
            &progress.to_string(),
            &self.progress.complete.to_string(),
            &self.custom_trackers.join("\n"),
        ]);
        put(out, "savedAt", Some(self.saved_at));
        links::seal(out, links::MANIFEST, secrets);
        put(
            out,
            "browser",
            sign_in.and_then(|text| secrets.seal(&text).ok()),
        );
        if !self.custom_trackers.is_empty() {
            put(out, "customTrackers", Some(self.custom_trackers.clone()));
        }
        match Self::read(&object, false, None) {
            Err(why) => return refused(why),
            Ok(read) if read.publication != self.publication => {
                return refused("its final place would be lost");
            }
            Ok(read) if read.missing != self.missing || !progress::can_be_read(&self.progress) => {
                return refused("its progress is not in whole numbers");
            }
            Ok(_) => {}
        }
        let out = &mut object;
        put(out, "progress", Some(progress));
        put(out, "complete", Some(self.progress.complete));
        let bytes = Value::Object(object).to_string().into_bytes();
        if !Limits::MANIFEST.allow(&bytes) {
            return refused("it has too many parts");
        }
        Ok(Written { bytes, print })
    }

    /// A manifest of either version, whose id is already known to be `id`. Fails, saying why, when
    /// it can't be restored.
    pub(crate) fn read(
        manifest: &Object,
        is_old: bool,
        secrets: Option<&dyn SecretStore>,
    ) -> Result<Self, &'static str> {
        let opened = secrets.and_then(|secrets| links::open(manifest, links::MANIFEST, secrets));
        let manifest = opened.as_ref().map_or(manifest, |opened| &opened.record);
        let state = manifest.object("state").ok_or("it has no state")?;
        let saved_at = manifest.millis("savedAt").unwrap_or(0);
        let kind = state
            .text("kind")
            .and_then(record::kind_from)
            .ok_or("it is of an unknown kind")?;

        // The plan first, as nothing is worth anything without it.
        let (unit, old_units) = match kind {
            DownloadKind::Http | DownloadKind::Telegram => (Some("blockSizeBytes"), "totalBlocks"),
            DownloadKind::Torrent => (Some("pieceLength"), "totalPieces"),
            DownloadKind::Nzb | DownloadKind::Ftp => (None, "totalBlocks"),
        };
        let units = if is_old {
            state.get(old_units)
        } else {
            manifest.get("units")
        };
        let plan = units
            .and_then(|units| progress::read_plan(state, unit, units))
            .ok_or("its plan is not in whole numbers")?;

        let mut info = record::read_info(state, saved_at)?;
        if opened.as_ref().is_some_and(|opened| opened.is_cut)
            && !matches!(info.status, DownloadStatus::Completed { .. })
        {
            info.fail(links::cannot_be_opened(), true, saved_at);
        }
        // Taken for a download, the user's own file would be its partial one. Uploads are of
        // version 9 (see `uploads.rs`).
        if info.direction != Direction::Download {
            return Err("it is an upload");
        }
        if !(info.destination_path.as_ref()).is_some_and(|path| path.is_absolute()) {
            return Err("its destination is not a full path");
        }
        if kind == DownloadKind::Torrent && u32::try_from(plan.unit_bytes).is_err() {
            return Err("its pieces are too large");
        }
        let details =
            record::read_details(state, kind).ok_or("its choice of files makes no sense")?;
        let files = match &details {
            Details::Torrent(torrent) => Some(&torrent.files),
            _ => None,
        };

        let request_key = if is_old { "requestPayload" } else { "request" };
        let mut request = request::read(
            manifest.object(request_key).ok_or("it has no request")?,
            kind,
            files,
        )?;
        if let StartSource::Http(http) = &mut request.source {
            // Without its sign-in the download still goes on.
            http.browser = secrets
                .zip(manifest.text("browser"))
                .and_then(|(secrets, sealed)| secrets.unseal(sealed).ok())
                .and_then(|text| browser::read(&text));
        }
        let progress = if is_old {
            progress::read_old(manifest)
        } else {
            progress::read(manifest)
        };
        let missing = manifest.list("missing").unwrap_or_default().iter();
        Ok(Self {
            saved_at,
            info,
            details,
            units: plan.units,
            progress,
            missing: missing.filter_map(count).collect(),
            partial_path: manifest
                .full_path("partialPath")
                .ok_or("its partial file is not a full path")?,
            partial: match manifest.get("partialIdentity").map(read_file) {
                Some(SavedFile::Known(partial)) => Some(partial),
                _ => None,
            },
            files: manifest
                .list("partialFiles")
                .unwrap_or_default()
                .iter()
                .map(read_file)
                .collect(),
            publication: manifest
                .full_path("publicationPath")
                .map(|path| Publication {
                    path,
                    identity: manifest
                        .object("publicationIdentity")
                        .and_then(read_identity),
                }),
            request,
            custom_trackers: manifest.texts("customTrackers"),
        })
    }
}

/// `null`, `true` or `"<volume>:<file>"`.
fn write_file(file: &SavedFile) -> Value {
    match file {
        SavedFile::NotWritten => Value::Null,
        SavedFile::Written => true.into(),
        SavedFile::Known(file) => format!("{}:{}", file.volume(), file.file()).into(),
    }
}

/// Anything odd is a file not known to be the download's, so it is left alone.
fn read_file(file: &Value) -> SavedFile {
    if *file == Value::Bool(true) {
        return SavedFile::Written;
    }
    let identity = file.as_str().and_then(|file| file.split_once(':'));
    identity
        .and_then(|(volume, file)| FileIdentity::from_saved(volume, file))
        .map_or(SavedFile::NotWritten, SavedFile::Known)
}

/// As text, because a JSON number may lose digits on the way.
fn write_identity(identity: SavedIdentity) -> Value {
    match identity {
        SavedIdentity::Exact(own) => json!({ "volume": own.volume(), "file": own.file() }),
        SavedIdentity::Rounded { dev, ino } => json!({ "dev": dev, "ino": ino }),
    }
}

fn read_identity(identity: &Object) -> Option<SavedIdentity> {
    if let Some((volume, file)) = identity.text("volume").zip(identity.text("file")) {
        return FileIdentity::from_saved(volume, file).map(SavedIdentity::Exact);
    }
    Some(SavedIdentity::Rounded {
        dev: identity.get("dev")?.as_f64()?,
        ino: identity.get("ino")?.as_f64()?,
    })
}

/// The id a manifest gives itself.
pub(crate) fn id_in(manifest: &Object) -> Option<DownloadId> {
    manifest.object("state")?.text("id")?.parse().ok()
}

/// What a download is made from, kept byte for byte beside its manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFile {
    Torrent,
    Nzb,
}

impl SourceFile {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Torrent => "metadata.torrent",
            Self::Nzb => "metadata.nzb",
        }
    }
}

/// What became of a save that didn't fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    Yes,
    /// A later state is saved already, or the download was removed: nothing was written.
    Outdated,
}

/// What a launch finds.
#[derive(Debug, Default)]
pub struct FoundDownloads {
    /// As saved: none is checked against its partial file yet.
    pub manifests: Vec<Manifest>,
    pub uploads: Vec<FoundUpload>,
    /// The ones that can't be used, to tell the user of.
    pub problems: Vec<Problem>,
}

/// A saved download that can't be used now. Nothing of it was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub id: DownloadId,
    pub kind: ProblemKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    /// Made by a newer version of the app, which can still use it. Left as it is.
    Newer { version: u64 },
    /// It could not be read, which may pass. Left as it is, for the next launch.
    Unreadable { error: Error },
    /// It is damaged. Its folder was moved to `to`; its partial file, if any, stays where it is.
    SetAside { to: PathBuf, reason: String },
    /// It is damaged, and its folder could not be moved. The next launch tries again.
    Stuck { reason: String, error: Error },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Saved download {} ", self.id)?;
        match &self.kind {
            ProblemKind::Newer { version } => {
                write!(f, "was made by a newer version (format {version})")
            }
            ProblemKind::Unreadable { error } => write!(f, "could not be read: {error}"),
            ProblemKind::SetAside { to, reason } => {
                write!(f, "is damaged ({reason}) and was kept in {}", to.display())
            }
            ProblemKind::Stuck { reason, error } => {
                write!(f, "is damaged ({reason}) and could not be moved: {error}")
            }
        }
    }
}

enum Found {
    Download(Box<Manifest>),
    Upload(Box<FoundUpload>),
}

/// One download's place in line: its saves run one at a time.
#[derive(Default)]
pub(crate) struct Turn {
    /// The state last saved.
    pub revision: Option<u64>,
    /// What was last saved, as [`print_of`] tells it.
    print: Option<u64>,
    pub removed: bool,
}

/// A record as it is written.
pub(crate) struct Written {
    pub bytes: Vec<u8>,
    pub print: u64,
}

/// Tells records apart by all that is in them, given in parts. To be asked before anything is
/// sealed, which looks different each time, and without the time of the save.
pub(crate) fn print_of<'a>(parts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.into_iter().for_each(|part| part.hash(&mut hasher));
    hasher.finish()
}

/// The folder of unfinished downloads.
pub struct Downloads {
    root: PathBuf,
    /// Where damaged ones go.
    aside: PathBuf,
    /// Where what is kept of finished uploads is.
    pub(crate) finished: PathBuf,
    pub(crate) disk: Arc<dyn Disk>,
    secrets: Arc<dyn SecretStore>,
    turns: Mutex<BTreeMap<DownloadId, Arc<Mutex<Turn>>>>,
    only_changes: AtomicBool,
}

impl Downloads {
    pub(crate) fn new(folder: &Path, secrets: Arc<dyn SecretStore>, disk: Arc<dyn Disk>) -> Self {
        Self {
            root: folder.join("downloads"),
            aside: folder.join("damaged-downloads"),
            finished: folder.join("finished-uploads"),
            disk,
            secrets,
            turns: Mutex::default(),
            only_changes: AtomicBool::new(false),
        }
    }

    /// From now on a download that is on the disk as it is already, but for the time of its save, is
    /// not written again. For quitting, when everything is saved once more and nothing runs.
    pub fn save_only_changes(&self) {
        self.only_changes.store(true, Ordering::Relaxed);
    }

    pub(crate) fn folder(&self, id: DownloadId) -> PathBuf {
        // An id is a number, so it can't name a folder elsewhere.
        self.root.join(id.to_string())
    }

    pub(crate) fn turn(&self, id: DownloadId) -> Arc<Mutex<Turn>> {
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        turns.entry(id).or_default().clone()
    }

    /// Saves a download, creating its folder if need be.
    ///
    /// `sync_partial` must return once what has been written to the partial file is on the disk
    /// itself. It runs after `manifest` was taken and before anything is written, because a
    /// manifest must never claim bytes that a power cut could still take. Where there is nothing
    /// to flush, pass `|| Ok(())`.
    ///
    /// `revision` counts the states taken of this download, up by at least one each time. Saves
    /// can overtake each other on their way here; an older state never replaces a newer one.
    pub fn save(
        &self,
        manifest: &Manifest,
        revision: u64,
        sync_partial: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Saved, Error> {
        let id = manifest.info.id;
        self.save_written(
            id,
            revision,
            || manifest.write(&*self.secrets),
            sync_partial,
        )
    }

    pub(crate) fn save_written(
        &self,
        id: DownloadId,
        revision: u64,
        write: impl FnOnce() -> Result<Written, Error>,
        sync_partial: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Saved, Error> {
        let turn = self.turn(id);
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        if turn.removed || turn.revision.is_some_and(|saved| saved >= revision) {
            return Ok(Saved::Outdated);
        }
        let Written { bytes, print } = write()?;
        if self.only_changes.load(Ordering::Relaxed) && turn.print == Some(print) {
            turn.revision = Some(revision);
            return Ok(Saved::Yes);
        }
        sync_partial()?;
        let folder = self.folder(id);
        let path = folder.join(MANIFEST);
        refuse_link(&folder)
            .and_then(|()| replace_file(&*self.disk, &path, &bytes, MANIFEST_TRIES))
            .map_err(|error| Error::from_disk(&error))?;
        turn.revision = Some(revision);
        turn.print = Some(print);
        Ok(Saved::Yes)
    }

    /// Keeps the file a torrent or NZB download is made from. Do so before its first save: it
    /// can't be restored without it.
    pub fn save_source(
        &self,
        id: DownloadId,
        source: SourceFile,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let turn = self.turn(id);
        let turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        if turn.removed {
            return Ok(());
        }
        if bytes.len() as u64 > LARGEST_SOURCE {
            return Err(Error::from_disk(&io::ErrorKind::FileTooLarge.into()));
        }
        let folder = self.folder(id);
        refuse_link(&folder)
            .and_then(|()| replace_file(&*self.disk, &folder.join(source.name()), bytes, TRIES))
            .map_err(|error| Error::from_disk(&error))
    }

    /// `None` if there is none, and so the download can't be restored.
    pub fn read_source(
        &self,
        id: DownloadId,
        source: SourceFile,
    ) -> Result<Option<Vec<u8>>, Error> {
        let path = self.folder(id).join(source.name());
        match retry(&*self.disk, TRIES, || self.disk.read(&path, LARGEST_SOURCE)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::from_disk(&error)),
        }
    }

    /// Forgets a download: one finished, cancelled or removed. No save brings it back. Its partial
    /// file is the caller's to delete.
    ///
    /// If this fails the download is still saved, and can be saved and removed again. It does if a
    /// link has taken its folder's place, as what is behind that isn't the app's.
    pub fn remove(&self, id: DownloadId) -> Result<(), Error> {
        let turn = self.turn(id);
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = self.folder(id);
        refuse_link(&folder).map_err(|error| Error::from_disk(&error))?;
        let renamed = retry(&*self.disk, MANIFEST_TRIES, || {
            self.disk
                .rename(&folder.join(MANIFEST), &folder.join(REMOVED))
        });
        match renamed {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(Error::from_disk(&error));
            }
            _ => turn.removed = true,
        }
        // It is gone for good; what can't be deleted now, the next launch clears.
        let _ = self.clear_removed(&folder);
        Ok(())
    }

    /// Deletes a removed download's folder. What says that it was removed goes last: without it, the
    /// files that were left would look like a damaged download.
    fn clear_removed(&self, folder: &Path) -> io::Result<()> {
        for entry in self.disk.list(folder)? {
            let path = folder.join(&entry.name);
            if entry.is_folder {
                self.disk.remove_folder(&path)?;
            } else if entry.name != REMOVED {
                self.disk.remove_file(&path)?;
            }
        }
        self.disk.remove_folder(folder)
    }

    /// Moves a download that can't be restored out of the way, for the caller that found out: its
    /// plan doesn't add up, say. Nothing is deleted. Returns where its folder is now.
    pub fn set_aside(&self, id: DownloadId) -> Result<PathBuf, Error> {
        let turn = self.turn(id);
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let to = self
            .move_aside(id)
            .map_err(|error| Error::from_disk(&error))?;
        turn.removed = true;
        Ok(to)
    }

    fn move_aside(&self, id: DownloadId) -> io::Result<PathBuf> {
        self.disk.make_folder(&self.aside)?;
        let names = (1..10_000).map(|n| match n {
            1 => self.aside.join(id.to_string()),
            _ => self.aside.join(format!("{id}-{n}")),
        });
        move_to_free(&*self.disk, &self.folder(id), names)
    }

    /// Reads every saved download. For the launch, before anything is saved.
    ///
    /// Fails only if the folder itself can't be read; start without the downloads then, but say
    /// so, as they are still there. Folders that aren't named for a download are left alone.
    pub fn load(&self) -> Result<FoundDownloads, Error> {
        let entries = match self.disk.list(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(Error::from_disk(&error)),
        };
        let mut ids: Vec<DownloadId> = entries
            .iter()
            .filter(|entry| entry.is_folder)
            .filter_map(|entry| entry.name.to_str()?.parse().ok())
            .collect();
        ids.sort_unstable();
        let mut found = FoundDownloads::default();
        for id in ids {
            match self.load_one(id) {
                Ok(None) => {}
                Ok(Some(Found::Download(manifest))) => found.manifests.push(*manifest),
                Ok(Some(Found::Upload(upload))) => found.uploads.push(*upload),
                Err(kind) => found.problems.push(Problem { id, kind }),
            }
        }
        Ok(found)
    }

    /// `None` if nothing was saved, or it was removed.
    fn load_one(&self, id: DownloadId) -> Result<Option<Found>, ProblemKind> {
        let turn = self.turn(id);
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let unreadable = |error| ProblemKind::Unreadable {
            error: Error::from_disk(&error),
        };
        let folder = self.folder(id);
        let read =
            read_json(&*self.disk, &folder.join(MANIFEST), Limits::MANIFEST).map_err(unreadable)?;
        let damage = match read {
            Contents::Missing => {
                let files = self.disk.list(&folder).map_err(unreadable)?;
                let was_removed = files.iter().any(|file| file.name == REMOVED);
                let is_unsaved = files
                    .iter()
                    .all(|file| is_before_saving(&file.name.to_string_lossy()));
                if was_removed || is_unsaved {
                    let _ = self.clear_removed(&folder);
                    return Ok(None);
                }
                "it has no manifest".to_owned()
            }
            Contents::Damaged(reason) => reason,
            // Nothing here writes such values.
            Contents::Repaired(_) => "some of its text or numbers make no sense".to_owned(),
            Contents::Json(Value::Object(manifest)) => {
                if let Some(version) = newer_version(&manifest) {
                    // Nothing here may save over it.
                    turn.removed = true;
                    return Err(ProblemKind::Newer { version });
                }
                let version = manifest.count("version");
                if !matches!(version, Some(VERSION | UPLOAD_VERSION)) {
                    "its format is unknown".to_owned()
                } else if id_in(&manifest) != Some(id) {
                    "it is for another download".to_owned()
                } else if version == Some(UPLOAD_VERSION) {
                    match self.read_upload(&folder, &manifest).map_err(unreadable)? {
                        Ok(upload) => {
                            self.clear_temporaries(&folder);
                            return Ok(Some(Found::Upload(Box::new(upload))));
                        }
                        Err(reason) => reason,
                    }
                } else {
                    match Manifest::read(&manifest, false, Some(&*self.secrets)) {
                        Ok(manifest) => {
                            self.clear_temporaries(&folder);
                            return Ok(Some(Found::Download(Box::new(manifest))));
                        }
                        Err(reason) => reason.to_owned(),
                    }
                }
            }
            Contents::Json(_) => "it holds something else".to_owned(),
        };
        Err(match self.move_aside(id) {
            Ok(to) => ProblemKind::SetAside { to, reason: damage },
            Err(error) => ProblemKind::Stuck {
                reason: damage,
                error: Error::from_disk(&error),
            },
        })
    }

    /// Removes what a save cut short has left. Best effort.
    fn clear_temporaries(&self, folder: &Path) {
        let (torrent, nzb) = (SourceFile::Torrent.name(), SourceFile::Nzb.name());
        let files = [MANIFEST, PLAN, STOPPED, torrent, nzb];
        for entry in self.disk.list(folder).unwrap_or_default() {
            let name = entry.name.to_string_lossy();
            if !entry.is_folder && files.iter().any(|file| is_temporary(&name, file)) {
                let _ = self.disk.remove_file(&folder.join(&entry.name));
            }
        }
    }
}

/// Whether a file can be there before the first manifest is: alone, it is of a download that was
/// never saved.
fn is_before_saving(name: &str) -> bool {
    name.ends_with(".tmp") || [PLAN, STATES, HASHES].contains(&name)
}

/// The version of a manifest later than the ones known here.
pub(crate) fn newer_version(manifest: &Object) -> Option<u64> {
    let version = manifest.get("version")?;
    // One too large to count to is no version of the past either.
    let newer = version
        .as_f64()
        .filter(|version| *version > UPLOAD_VERSION as f64);
    newer.map(|_| count(version).unwrap_or(u64::MAX))
}
