//! A download of several files, written in place in a folder of its own.
//!
//! The folder is new when it is claimed, so what the download puts in it is its own. The user may
//! add files or move things about at any time: every path is looked at again before a file is
//! opened or deleted, links are never followed, and anything not ours is left alone.
//!
//! Which files are ours is known by their identities, saved with the download. A crash can come
//! before the save, so each file also carries a mark from the moment it exists, on the drives that
//! can keep one, until the download is finished.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::{FileIdentity, SavedFile};

use crate::claim::{claim, must_be_absolute};
use crate::disk::{self, Info};
use crate::gate::{Gate, not_open};
use crate::identity::identity_of;
use crate::names::{NameUse, SafeFileName};
use crate::relative::{RelativePath, below, refuse_collisions};

/// How many files stay open between writes. A torrent can have tens of thousands.
const MAX_OPEN: usize = 256;

/// A download's folder. Dropping it closes the files and leaves them on the disk.
///
/// Files are named by their place in the list given at the start. Threads may write to different
/// files, or to one, at the same time.
pub struct FolderPartial {
    tree: Tree,
    identity: FileIdentity,
    gate: Gate<OpenFiles>,
}

struct OpenFiles {
    slots: Vec<Mutex<Slot>>,
    /// The open ones, longest open first.
    order: Mutex<VecDeque<usize>>,
    /// Written to since the last sync.
    unsynced: Mutex<BTreeSet<usize>>,
    /// Held through a whole sync: a second one mustn't say it is done while the first still is at
    /// the files both were asked for.
    syncing: Mutex<()>,
    /// Which file is whose, so that two names for one file (its short one, say) never pass for two
    /// files. Locked after a slot, never before.
    owners: Mutex<HashMap<FileIdentity, usize>>,
    /// Keeps every other copy of the app out of the folder.
    _alone: OwnedHandle,
}

#[derive(Default)]
struct Slot {
    file: Option<Arc<File>>,
    /// Which file is this download's.
    saved: SavedFile,
}

impl OpenFiles {
    fn new(saved: impl IntoIterator<Item = SavedFile>, alone: OwnedHandle) -> Self {
        let mut owners = HashMap::new();
        let slots = saved.into_iter().enumerate().map(|(index, saved)| {
            let saved = match saved {
                // A damaged record: it can't be both.
                SavedFile::Known(file) if *owners.entry(file).or_insert(index) != index => {
                    SavedFile::NotWritten
                }
                saved => saved,
            };
            Mutex::new(Slot { file: None, saved })
        });
        Self {
            slots: slots.collect(),
            order: Mutex::default(),
            unsynced: Mutex::default(),
            syncing: Mutex::default(),
            owners: Mutex::new(owners),
            _alone: alone,
        }
    }

    /// Takes `file` to be the download's file `index` from now on.
    fn adopt(&self, slot: &mut Slot, index: usize, file: FileIdentity) {
        let mut owners = lock(&self.owners);
        if let SavedFile::Known(before) = slot.saved {
            owners.remove(&before);
        }
        owners.insert(file, index);
        slot.saved = SavedFile::Known(file);
    }

    /// Takes the download to have no file `index`: whatever gets its name isn't ours.
    fn disown(&self, slot: &mut Slot, index: usize) {
        if let SavedFile::Known(before) = slot.saved {
            lock(&self.owners).remove(&before);
        }
        *slot = Slot::default();
        lock(&self.unsynced).remove(&index);
    }

    fn slot(&self, index: usize) -> io::Result<MutexGuard<'_, Slot>> {
        self.slots.get(index).map(lock).ok_or_else(no_such_file)
    }

    /// Closes the files that have been open longest, past the limit. Writes under way keep theirs
    /// until they are done.
    fn opened(&self, index: usize) {
        let mut order = lock(&self.order);
        order.push_back(index);
        while order.len() > MAX_OPEN {
            let Some(oldest) = order.pop_front() else {
                return;
            };
            match self.slots.get(oldest).map(Mutex::try_lock) {
                Some(Ok(mut slot)) => slot.file = None,
                Some(Err(TryLockError::Poisoned(slot))) => slot.into_inner().file = None,
                // Being opened just now.
                Some(Err(TryLockError::WouldBlock)) => {
                    order.push_back(oldest);
                    return;
                }
                None => {}
            }
        }
    }

    fn close(&self) {
        for slot in &self.slots {
            lock(slot).file = None;
        }
        lock(&self.order).clear();
    }
}

/// A panic elsewhere can't leave any of these half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn no_such_file() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "this download has no file with that number",
    )
}

impl FolderPartial {
    /// Creates `name` in `parent`, or the first free `name (1)`, `name (2)`…, as the folder for
    /// `files`. The files themselves appear as they are first written.
    pub fn create(
        parent: &Path,
        name: &SafeFileName,
        files: Vec<RelativePath>,
    ) -> Result<Self, Error> {
        refuse_collisions(&files)?;
        let (root, (identity, alone)) = claim(parent, name, NameUse::Folder, |path| {
            fs::create_dir(path)?;
            identity_of(path)
                .and_then(|identity| Ok(Some((identity, disk::hold_alone(&identity)?))))
                .inspect_err(|_| {
                    // Only goes if it is empty, as it was made.
                    let _ = fs::remove_dir(path);
                })
        })?;
        let saved = files.iter().map(|_| SavedFile::NotWritten);
        Ok(Self {
            gate: Gate::new(OpenFiles::new(saved, alone)),
            tree: Tree {
                root,
                identity: Some(identity),
                files,
            },
            identity,
        })
    }

    /// Opens the folder of a saved download: only if it is still the same one. `files` as given
    /// to [`Self::create`], and `saved` as [`Self::saved_files`] gave it. A file that `saved`
    /// doesn't know of is only the download's if it has the mark of one.
    ///
    /// Fails with [`ErrorKind::FileNotFound`] if it is gone or another has its name. Fails too
    /// while it is open already, here or in another copy of the app.
    pub fn open(
        path: &Path,
        identity: &FileIdentity,
        files: Vec<RelativePath>,
        saved: &[SavedFile],
    ) -> Result<Self, Error> {
        must_be_absolute(path)?;
        refuse_collisions(&files)?;
        if saved.len() != files.len() {
            return Err(Error::new(
                ErrorKind::InvalidRequest,
                "The saved list of this download’s files doesn’t fit it.",
            ));
        }
        let tree = Tree {
            root: path.to_owned(),
            identity: Some(*identity),
            files,
        };
        tree.hold_root().map_err(|problem| problem.into_error())?;
        let alone = disk::hold_alone(identity).map_err(|error| Error::from_disk(&error))?;
        let open = OpenFiles::new(saved.iter().copied(), alone);
        // What the last run wrote may never have been flushed.
        lock(&open.unsynced).extend(0..saved.len());
        Ok(Self {
            gate: Gate::new(open),
            tree,
            identity: *identity,
        })
    }

    /// Where the folder is, now and once the download is complete.
    pub fn path(&self) -> &Path {
        &self.tree.root
    }

    /// Save it with the download: it is what proves the folder ours after a restart.
    pub fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    /// Which files are the download's by now. Save it with the download, as [`Self::open`] wants it.
    pub fn saved_files(&self) -> Result<Vec<SavedFile>, Error> {
        self.gate.enter(|files| Ok(saved_in(files)))
    }

    /// Writes all of `data` at `offset` in file `index`, creating it and its folders if need be.
    /// Once this returns, a crash of the app can't lose it, though only [`Self::sync`] saves it
    /// from a power cut.
    pub fn write_at(&self, index: usize, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.with_file(index, true, |files, file| {
            disk::write_all_at(file, offset, data)?;
            lock(&files.unsynced).insert(index);
            Ok(())
        })
    }

    /// Fills `buffer` from `offset` in file `index`; how many bytes there were before its end.
    /// Fails with [`ErrorKind::FileNotFound`] if nothing has been written to the file yet.
    pub fn read_at(&self, index: usize, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        self.with_file(index, false, |_, file| disk::read_at(file, offset, buffer))
    }

    /// Makes file `index` exactly this long, creating it if need be: for an empty file, or once
    /// the real size of one is known. What that adds reads as zeros.
    pub fn set_size(&self, index: usize, size: u64) -> Result<(), Error> {
        self.with_file(index, true, |files, file| {
            file.set_len(size)?;
            lock(&files.unsynced).insert(index);
            Ok(())
        })
    }

    /// The size of file `index`, or `None` if it isn't there: looked up on the disk each time.
    pub fn size(&self, index: usize) -> Result<Option<u64>, Error> {
        self.gate.enter(|files| {
            let slot = files.slot(index)?;
            Ok(match self.tree.find(index) {
                Ok(Some((path, seen))) if self.is_ours(files, index, &slot, &path, &seen) => {
                    Ok(Some(seen.size))
                }
                Ok(Some(_)) => Err(Problem::NotOurs.into_error()),
                // Not there because the whole folder is gone is another matter.
                Ok(None) => self.check().map(|()| None),
                Err(problem) => Err(problem.into_error()),
            })
        })?
    }

    /// Has file `index`, which was written to but has been deleted or moved away since, written
    /// anew. Drop its progress first. Until this is called, everything that counts on the file
    /// fails. Fails if the file is there.
    pub fn start_over(&self, index: usize) -> Result<(), Error> {
        self.gate.enter(|files| {
            let mut slot = files.slot(index)?;
            Ok(match self.tree.find(index) {
                Ok(Some((path, seen))) if self.is_ours(files, index, &slot, &path, &seen) => {
                    Err(Error::other("This file of the download is still there."))
                }
                Ok(_) => {
                    files.disown(&mut slot, index);
                    self.check()
                }
                Err(problem) => Err(problem.into_error()),
            })
        })?
    }

    /// Fails unless the folder is still there and still ours.
    pub fn check(&self) -> Result<(), Error> {
        self.tree
            .hold_root()
            .map(drop)
            .map_err(|problem| problem.into_error())
    }

    /// Whether the file seen at `path` is the download's file `index`.
    fn is_ours(
        &self,
        files: &OpenFiles,
        index: usize,
        slot: &Slot,
        path: &Path,
        seen: &Info,
    ) -> bool {
        match slot.saved {
            SavedFile::Known(ours) if ours == seen.identity => true,
            SavedFile::Written => {
                let owner = lock(&files.owners).get(&seen.identity).copied();
                owner.is_none_or(|owner| owner == index)
            }
            // Made since the record was saved, perhaps.
            _ => disk::mark_of(path).is_some_and(|mark| mark == self.mark(index, seen)),
        }
    }

    /// What marks file `index`. It names the file itself, so that a copy's mark means nothing.
    fn mark(&self, index: usize, seen: &Info) -> String {
        let id = |id: &FileIdentity| format!("{}:{}", id.volume(), id.file());
        format!("{} {index} {}", id(&self.identity), id(&seen.identity))
    }

    fn with_file<R>(
        &self,
        index: usize,
        create: bool,
        action: impl FnOnce(&OpenFiles, &File) -> io::Result<R>,
    ) -> Result<R, Error> {
        let result = self.gate.enter(|files| {
            Ok(match self.file(files, index, create) {
                Ok(file) => Ok(action(files, &file)?),
                Err(problem) => Err(problem.into_error()),
            })
        });
        result?
    }

    /// File `index`, opened if it isn't yet. Threads that want the same one wait for each other.
    fn file(&self, files: &OpenFiles, index: usize, create: bool) -> Result<Arc<File>, Problem> {
        let mut slot = files.slot(index)?;
        if let Some(file) = &slot.file {
            return Ok(Arc::clone(file));
        }
        let relative = self.tree.files.get(index).ok_or_else(no_such_file)?;
        let (_held, path) = self.tree.hold_folders(relative, create)?;
        let (file, seen) = match disk::look(&path) {
            Ok(seen) => {
                refuse_link_or_folder(&seen)?;
                // Another name for the same data could be a file of the user's elsewhere.
                if seen.links > 1 || !self.is_ours(files, index, &slot, &path, &seen) {
                    return Err(Problem::NotOurs);
                }
                (disk::open_seen(&path, disk::READ_WRITE, &seen)?, seen)
            }
            // Once it has been there, a new and empty one would hide what was lost.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && create
                    && slot.saved == SavedFile::NotWritten =>
            {
                disk::create_marked(&path, |seen| self.mark(index, seen))?
            }
            Err(error) => return Err(error.into()),
        };
        let file = Arc::new(file);
        slot.file = Some(Arc::clone(&file));
        files.adopt(&mut slot, index, seen.identity);
        drop(slot);
        files.opened(index);
        Ok(file)
    }

    /// Puts everything written so far on the disk itself. Take the state to save before calling
    /// this, so that it never claims more than was made safe.
    ///
    /// Fails if the folder, or any file ever written to, has been deleted or replaced. After an
    /// error the same files are still due. The first one after [`Self::open`] flushes every file.
    pub fn sync(&self) -> Result<(), Error> {
        self.gate
            .enter(|files| Ok(self.sync_files(files, |_| None)))?
    }

    /// Checks every file written to, and flushes those due. One with an `expected` size must be
    /// there and that long.
    fn sync_files(
        &self,
        files: &OpenFiles,
        expected: impl Fn(usize) -> Option<u64>,
    ) -> Result<(), Error> {
        let _turn = lock(&files.syncing);
        self.check()?;
        let mut due = std::mem::take(&mut *lock(&files.unsynced));
        // Files next to each other in the list are mostly in one folder.
        let mut held: Option<(&[String], Vec<File>)> = None;
        for (index, relative) in self.tree.files.iter().enumerate() {
            let result = self.sync_file(
                files,
                index,
                relative,
                &mut held,
                due.contains(&index),
                expected(index),
            );
            if let Err(problem) = result {
                lock(&files.unsynced).append(&mut due);
                return Err(problem.into_error());
            }
            due.remove(&index);
        }
        Ok(())
    }

    fn sync_file<'a>(
        &'a self,
        files: &OpenFiles,
        index: usize,
        relative: &'a RelativePath,
        held: &mut Option<(&'a [String], Vec<File>)>,
        is_due: bool,
        expected: Option<u64>,
    ) -> Result<(), Problem> {
        let was_written = files.slot(index)?.saved != SavedFile::NotWritten;
        if !was_written && !is_due && expected.is_none() {
            return Ok(());
        }
        let folder = relative.folder_names();
        let mut look = || {
            if !matches!(held, Some((names, _)) if *names == folder) {
                *held = None;
                *held = Some((folder, self.tree.hold_folders(relative, false)?.0));
            }
            let path = relative.under(&self.tree.root);
            let seen = disk::look(&path)?;
            Ok((path, seen))
        };
        let must_be_there = was_written || expected.is_some();
        let (path, seen) = match look() {
            Err(Problem::Disk(error))
                if error.kind() == io::ErrorKind::NotFound && !must_be_there =>
            {
                return Ok(());
            }
            found => found?,
        };
        {
            let mut slot = files.slot(index)?;
            let is_file = !seen.is_link() && !seen.is_folder();
            if is_file && self.is_ours(files, index, &slot, &path, &seen) {
                files.adopt(&mut slot, index, seen.identity);
            } else if must_be_there {
                refuse_link_or_folder(&seen)?;
                return Err(Problem::Replaced);
            } else {
                // Somebody else's, at the path of a file that was never written.
                return Ok(());
            }
        }
        if expected.is_some_and(|expected| expected != seen.size) {
            return Err(Problem::WrongSize);
        }
        if is_due {
            // Its own handle, so that no write waits for the flush.
            disk::open_seen(&path, disk::READ_WRITE, &seen)?.sync_all()?;
        }
        Ok(())
    }

    /// Finishes the download where it is: deletes the files in `unwanted` and the folders that
    /// leaves empty, and puts the rest on the disk itself. Waits for writes under way.
    ///
    /// `expected` gives the size a file must have, by its place in the list; `None` where that
    /// isn't known, or the file may never have been written. If a file is missing, isn't ours or
    /// has another size, it isn't finished.
    ///
    /// Then calls `before` with the folder's path and which files are the download's, to save with
    /// [`Self::identity`]; its error is returned. It must not use this folder. Afterwards the files
    /// are closed, but can be used again.
    pub fn publish(
        &self,
        unwanted: &[usize],
        expected: impl Fn(usize) -> Option<u64>,
        before: impl FnOnce(&Path, &[SavedFile]) -> Result<(), Error>,
    ) -> Result<PathBuf, Error> {
        let taken = self.gate.take()?.ok_or_else(not_open)?;
        let files = taken.value().ok_or_else(not_open)?;
        self.check()?;
        self.delete_files(files, unwanted.iter().copied())?;
        let unwanted: BTreeSet<_> = unwanted.iter().collect();
        self.sync_files(files, |index| {
            expected(index).filter(|_| !unwanted.contains(&index))
        })?;
        files.close();
        let saved = saved_in(files);
        before(&self.tree.root, &saved)?;
        // From here on the record knows them.
        for (file, saved) in self.tree.files.iter().zip(&saved) {
            if matches!(saved, SavedFile::Known(_)) {
                disk::remove_mark(&file.under(&self.tree.root));
            }
        }
        Ok(self.tree.root.clone())
    }

    /// Deletes the download's own files, then its folders if that leaves them empty. Anything
    /// else in there stays, and so do the folders it is in. A folder that is gone is a success.
    ///
    /// Everything is checked first: if a folder has become a link, or a file a folder, nothing is
    /// deleted. After an error it can be tried again. Works after [`Self::publish`] too. Fails if
    /// the drive isn't connected, as the files are then still on it.
    pub fn discard(&self) -> Result<(), Error> {
        let Some(taken) = self.gate.take()? else {
            return Ok(());
        };
        let files = taken.value().ok_or_else(not_open)?;
        match self.tree.hold_root() {
            Ok(_) => self.delete_files(files, 0..self.tree.files.len())?,
            Err(Problem::Disk(error)) if error.kind() == io::ErrorKind::NotFound => {
                if !disk::drive_is_there(&self.tree.root) {
                    return Err(Error::from_disk(&disk::drive_is_gone()));
                }
            }
            Err(problem) => return Err(problem.into_error()),
        }
        self.tree.remove_folder_if_empty(&self.tree.root);
        taken.finish();
        Ok(())
    }

    fn delete_files(
        &self,
        files: &OpenFiles,
        indexes: impl Iterator<Item = usize> + Clone,
    ) -> Result<(), Error> {
        // Everything is looked at before anything goes.
        let mut found = Vec::new();
        for index in indexes.clone() {
            let slot = files
                .slot(index)
                .map_err(|error| Error::from_disk(&error))?;
            match self.tree.find(index) {
                Ok(Some((path, seen))) if self.is_ours(files, index, &slot, &path, &seen) => {
                    found.push((index, path, seen));
                }
                Ok(_) => {}
                // This download never wrote it, so it is somebody else's.
                Err(Problem::FileIsLink | Problem::FileIsFolder)
                    if slot.saved == SavedFile::NotWritten => {}
                Err(problem) => return Err(problem.into_error()),
            }
        }
        for index in indexes.clone() {
            if let Ok(mut slot) = files.slot(index) {
                slot.file = None;
            }
        }
        for (index, path, seen) in found {
            let relative = self.tree.files.get(index);
            let deleted = relative
                .ok_or_else(|| no_such_file().into())
                .and_then(|relative| {
                    let _held = self.tree.hold_folders(relative, false)?;
                    Ok(disk::delete_seen(&path, &seen)?)
                });
            match deleted {
                Err(Problem::Disk(error)) if error.kind() == io::ErrorKind::NotFound => {}
                other => other.map_err(Problem::into_error)?,
            }
            if let Ok(mut slot) = files.slot(index) {
                files.disown(&mut slot, index);
            }
        }
        // Also the ones that weren't there: what is at their paths now or later isn't ours.
        for index in indexes {
            if let Ok(mut slot) = files.slot(index) {
                files.disown(&mut slot, index);
            }
        }
        self.tree.remove_empty_folders();
        Ok(())
    }
}

fn saved_in(files: &OpenFiles) -> Vec<SavedFile> {
    files.slots.iter().map(|slot| lock(slot).saved).collect()
}

impl fmt::Debug for FolderPartial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderPartial")
            .field("identity", &self.identity)
            .field("files", &self.tree.files.len())
            .finish_non_exhaustive()
    }
}

/// The files of a finished download that are still there, for the Recycle Bin. Checked as
/// [`FolderPartial::discard`] checks: one link in the way, and none are given.
///
/// `identity` as saved with the download, or `None` if it wasn't.
pub fn owned_files(
    root: &Path,
    identity: Option<&FileIdentity>,
    files: Vec<RelativePath>,
) -> Result<Vec<PathBuf>, Error> {
    let tree = Tree::saved(root, identity, files)?;
    let mut found = Vec::new();
    for index in 0..tree.files.len() {
        let file = tree.find(index).map_err(Problem::into_error)?;
        found.extend(file.map(|(path, _)| path));
    }
    Ok(found)
}

/// Removes the download's folders that are empty, its own included, once [`owned_files`] are gone.
pub fn remove_empty_folders(
    root: &Path,
    identity: Option<&FileIdentity>,
    files: Vec<RelativePath>,
) -> Result<(), Error> {
    let tree = Tree::saved(root, identity, files)?;
    tree.remove_empty_folders();
    tree.remove_folder_if_empty(root);
    Ok(())
}

/// Why a file of the download can't be used.
enum Problem {
    Disk(io::Error),
    FolderIsLink,
    FileIsLink,
    FileIsFolder,
    NotOurs,
    /// Our own file isn't where it was.
    Replaced,
    WrongSize,
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Disk(error)
    }
}

impl Problem {
    fn into_error(self) -> Error {
        Error::other(match self {
            Self::Disk(error) => return Error::from_disk(&error),
            Self::Replaced => return Error::from_disk(&disk::replaced()),
            Self::WrongSize => {
                return Error::new(
                    ErrorKind::SizeMismatch,
                    "Download file size does not match the expected size",
                );
            }
            Self::FolderIsLink => {
                "The download’s folder is now a link. Manage its files in your file browser."
            }
            Self::FileIsLink => {
                "A file of this download is now a link. Manage it in your file browser."
            }
            Self::FileIsFolder => {
                "A file of this download is now a folder. Manage it in your file browser."
            }
            Self::NotOurs => {
                "The download’s folder has a file with the same name that Multi Streams didn’t put there. Move it and try again."
            }
        })
    }
}

fn refuse_link_or_folder(seen: &Info) -> Result<(), Problem> {
    if seen.is_link() {
        Err(Problem::FileIsLink)
    } else if seen.is_folder() {
        Err(Problem::FileIsFolder)
    } else {
        Ok(())
    }
}

/// A folder and the files meant to be in it.
struct Tree {
    root: PathBuf,
    identity: Option<FileIdentity>,
    files: Vec<RelativePath>,
}

impl Tree {
    fn saved(
        root: &Path,
        identity: Option<&FileIdentity>,
        files: Vec<RelativePath>,
    ) -> Result<Self, Error> {
        must_be_absolute(root)?;
        if files.is_empty() {
            return Err(Error::other(
                "Multi Streams can’t identify this download’s files. Remove it from the list or manage its files in your file browser.",
            ));
        }
        Ok(Self {
            root: root.to_owned(),
            identity: identity.copied(),
            files,
        })
    }

    fn hold_root(&self) -> Result<File, Problem> {
        let (folder, info) = hold(&self.root)?;
        match self.identity {
            Some(ours) if ours != info.identity => Err(disk::replaced().into()),
            _ => Ok(folder),
        }
    }

    /// Checks every folder on the way to a file, creating those missing if asked to, and keeps
    /// them from being swapped for a link until the result is dropped. The file's whole path too.
    fn hold_folders(
        &self,
        file: &RelativePath,
        create: bool,
    ) -> Result<(Vec<File>, PathBuf), Problem> {
        let mut held = vec![self.hold_root()?];
        for folder in file.folders() {
            let path = below(&self.root, &folder);
            if create {
                match fs::create_dir(&path) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error.into());
                    }
                    _ => {}
                }
            }
            held.push(hold(&path)?.0);
        }
        Ok((held, file.under(&self.root)))
    }

    /// Where file `index` is, if it is there and an ordinary file.
    fn find(&self, index: usize) -> Result<Option<(PathBuf, Info)>, Problem> {
        let relative = self.files.get(index).ok_or_else(no_such_file)?;
        let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
        let (_held, path) = match self.hold_folders(relative, false) {
            Ok(held) => held,
            Err(Problem::Disk(error)) if missing(&error) => return Ok(None),
            Err(problem) => return Err(problem),
        };
        match disk::look(&path) {
            Ok(seen) => {
                refuse_link_or_folder(&seen)?;
                Ok(Some((path, seen)))
            }
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Removes the folders its files were in, below its own, that are empty now.
    fn remove_empty_folders(&self) {
        if self.hold_root().is_err() {
            return;
        }
        let folders: BTreeSet<PathBuf> =
            self.files.iter().flat_map(RelativePath::folders).collect();
        // A folder sorts before what is in it, so backwards the deepest go first.
        for folder in folders.iter().rev() {
            // Held, those it is in can't be links.
            let parents = folder.ancestors().skip(1);
            let held: Result<Vec<_>, _> =
                parents.map(|path| hold(&below(&self.root, path))).collect();
            if held.is_ok() {
                self.remove_folder_if_empty(&below(&self.root, folder));
            }
        }
    }

    /// Tidying up: a folder that can't be removed does no harm.
    fn remove_folder_if_empty(&self, path: &Path) {
        let Ok(seen) = disk::look(path) else { return };
        let is_root = path == self.root;
        let ours = !is_root || self.identity.is_none_or(|ours| ours == seen.identity);
        if ours && seen.is_folder() && !seen.is_link() {
            // Windows refuses if there is anything in it.
            let _ = disk::delete_seen(path, &seen);
        }
    }
}

/// Holds the folder at `path`, if it really is one.
fn hold(path: &Path) -> Result<(File, Info), Problem> {
    let (folder, info) = disk::hold_folder(path)?;
    if info.is_link() {
        return Err(Problem::FolderIsLink);
    }
    if !info.is_folder() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
    }
    Ok((folder, info))
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use multi_streams_testkit::folder::{TestFolder, junction, names_in};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;

    fn paths(files: &[&str]) -> Vec<RelativePath> {
        files
            .iter()
            .map(|path| RelativePath::parse(path).unwrap())
            .collect()
    }

    fn create(parent: &TestFolder, files: &[&str]) -> FolderPartial {
        let name = SafeFileName::new("Show.S01");
        FolderPartial::create(parent.path(), &name, paths(files)).unwrap()
    }

    /// After a restart, with everything saved.
    fn reopen(partial: FolderPartial, files: &[&str]) -> FolderPartial {
        let saved = partial.saved_files().unwrap();
        reopen_with(partial, files, &saved)
    }

    fn reopen_with(partial: FolderPartial, files: &[&str], saved: &[SavedFile]) -> FolderPartial {
        let (path, identity) = (partial.path().to_owned(), *partial.identity());
        drop(partial);
        FolderPartial::open(&path, &identity, paths(files), saved).unwrap()
    }

    fn save_nothing(_: &Path, _: &[SavedFile]) -> Result<(), Error> {
        Ok(())
    }

    fn any_size(_: usize) -> Option<u64> {
        None
    }

    #[test]
    fn files_are_written_in_place_and_stay_there() {
        let parent = TestFolder::new();
        fs::create_dir(parent.join("Show.S01")).unwrap();
        let partial = create(&parent, &["a.mkv", r"Art\Big/b.jpg", "empty", "skipped"]);
        // A folder's name has no extension to keep last.
        assert_eq!(partial.path(), parent.join("Show.S01 (1)"));
        assert!(names_in(partial.path()).is_empty());
        partial.write_at(1, 3, b"def").unwrap();
        partial.write_at(1, 0, b"abc").unwrap();
        partial.write_at(0, 0, b"video").unwrap();
        partial.set_size(2, 0).unwrap();
        partial.sync().unwrap();
        partial.set_size(0, 3).unwrap();

        let mut saved = None;
        let published = partial
            .publish(&[], any_size, |path, files| {
                assert!(matches!(files[..3], [SavedFile::Known(_), ..]));
                assert_eq!(files[3], SavedFile::NotWritten);
                saved = Some(path.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(saved.as_deref(), Some(published.as_path()));
        assert_eq!(names_in(&published), ["Art", "a.mkv", "empty"]);
        assert_eq!(fs::read(published.join("a.mkv")).unwrap(), b"vid");
        let picture = published.join(r"Art\Big\b.jpg");
        assert_eq!(fs::read(&picture).unwrap(), b"abcdef");
        assert_ne!(fs::metadata(&picture).unwrap().file_attributes() & 0x200, 0);

        let mut buffer = [0; 4];
        assert_eq!(partial.read_at(1, 4, &mut buffer).unwrap(), 2);
        assert_eq!(&buffer[..2], b"ef");
        assert_eq!(partial.size(1).unwrap(), Some(6));
        assert_eq!(partial.size(3).unwrap(), None);
    }

    #[test]
    fn publishing_drops_what_was_not_chosen_and_nothing_else() {
        let parent = TestFolder::new();
        let partial = create(
            &parent,
            &["keep", "drop/a", "drop/deep/b", "mixed/c", "never"],
        );
        for index in 0..4 {
            partial.write_at(index, 0, b"x").unwrap();
        }
        fs::write(partial.path().join("mixed").join("personal.txt"), "mine").unwrap();
        fs::create_dir(partial.path().join("also mine")).unwrap();
        partial
            .publish(&[1, 2, 3, 4], any_size, save_nothing)
            .unwrap();
        assert_eq!(names_in(partial.path()), ["also mine", "keep", "mixed"]);
        assert_eq!(names_in(&partial.path().join("mixed")), ["personal.txt"]);
    }

    #[test]
    fn a_failed_save_is_reported_and_publishing_can_be_tried_again() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a"]);
        partial.write_at(0, 0, b"x").unwrap();
        let error = partial
            .publish(&[], any_size, |_, _| Err(Error::other("not saved")))
            .unwrap_err();
        assert_eq!(error.detail(), "not saved");
        partial.write_at(0, 1, b"y").unwrap();
        partial.publish(&[], any_size, save_nothing).unwrap();
        assert_eq!(fs::read(partial.path().join("a")).unwrap(), b"xy");
    }

    #[test]
    fn discarding_removes_its_own_files_and_leaves_a_users() {
        const FILES: &[&str] = &["a.bin", "sub/b.bin", "sub/deep/c.bin", "other/d.bin"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        for index in 0..4 {
            partial.write_at(index, 0, b"x").unwrap();
        }
        let root = partial.path().to_owned();
        fs::write(root.join("sub").join("personal.txt"), "keep me").unwrap();
        let partial = reopen(partial, FILES);
        partial.discard().unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(&root), ["sub"]);
        assert_eq!(names_in(&root.join("sub")), ["personal.txt"]);
        assert!(partial.write_at(0, 0, b"x").is_err());

        // With nothing else in it, the folder goes too.
        let partial = create(&parent, FILES);
        partial.write_at(2, 0, b"x").unwrap();
        partial.discard().unwrap();
        assert_eq!(parent.names(), ["Show.S01"]);
    }

    // The disk part of the junction case in e2e/removal.spec.ts

    #[test]
    fn a_folder_replaced_by_a_junction_is_not_followed() {
        const FILES: &[&str] = &["a.bin", "b.bin"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let root = partial.path().to_owned();
        let identity = *partial.identity();
        let partial = reopen(partial, FILES);
        fs::write(root.join("personal.txt"), "keep me").unwrap();
        let original = parent.join("original");
        fs::rename(&root, &original).unwrap();
        junction(&root, &original);

        let is_link = |error: Error| {
            let text = error.user_text().to_owned();
            assert!(text.contains("folder is now a link"), "{text}");
        };
        is_link(partial.discard().unwrap_err());
        is_link(partial.write_at(0, 0, b"evil").unwrap_err());
        is_link(partial.sync().unwrap_err());
        is_link(partial.publish(&[], any_size, save_nothing).unwrap_err());
        let nothing = [SavedFile::NotWritten; 2];
        is_link(FolderPartial::open(&root, &identity, paths(FILES), &nothing).unwrap_err());
        is_link(owned_files(&root, None, paths(FILES)).unwrap_err());
        assert_eq!(names_in(&original), ["a.bin", "b.bin", "personal.txt"]);
        assert_eq!(fs::read(original.join("a.bin")).unwrap(), b"a");

        fs::remove_dir(&root).unwrap();
        fs::rename(&original, &root).unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(&root), ["personal.txt"]);
    }

    #[test]
    fn a_junction_deeper_down_stops_everything_before_anything_is_deleted() {
        const FILES: &[&str] = &["a.bin", "sub/b.bin", "sub/deep/c.bin", "new/d.bin"];
        let parent = TestFolder::new();
        let outside = TestFolder::new();
        fs::create_dir(outside.join("deep")).unwrap();
        fs::write(outside.join("b.bin"), "outside").unwrap();
        fs::write(outside.join("deep").join("c.bin"), "outside").unwrap();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        junction(&partial.path().join("sub"), outside.path());
        junction(&partial.path().join("new"), outside.path());
        for index in 1..4 {
            assert!(partial.write_at(index, 0, b"evil").is_err());
            assert!(partial.set_size(index, 0).is_err());
            assert!(partial.read_at(index, 0, &mut [0]).is_err());
        }
        let partial = reopen(partial, FILES);
        assert!(partial.discard().is_err());
        assert!(partial.publish(&[0, 1], any_size, save_nothing).is_err());
        assert!(partial.path().join("a.bin").exists());
        assert_eq!(outside.names(), ["b.bin", "deep"]);
        assert_eq!(fs::read(outside.join("b.bin")).unwrap(), b"outside");

        remove_empty_folders(partial.path(), None, paths(FILES)).unwrap();
        assert_eq!(names_in(partial.path()), ["a.bin", "new", "sub"]);
    }

    #[test]
    fn a_file_replaced_by_a_link_or_a_folder_is_not_touched() {
        const FILES: &[&str] = &["a", "b"];
        let parent = TestFolder::new();
        let outside = TestFolder::new();
        fs::write(outside.join("precious"), "precious").unwrap();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        let root = partial.path().to_owned();
        // From the original app, whose record only says that both were written.
        let partial = reopen_with(partial, FILES, &[SavedFile::Written; 2]);

        junction(&root.join("b"), outside.path());
        assert!(partial.write_at(1, 0, b"x").is_err());
        assert!(partial.discard().is_err());
        fs::remove_dir(root.join("b")).unwrap();

        fs::create_dir(root.join("b")).unwrap();
        let error = partial.discard().unwrap_err();
        assert!(error.user_text().contains("is now a folder"));
        fs::remove_dir(root.join("b")).unwrap();

        // Another name for a file of the user's: deleting the name does no harm, writing would.
        fs::hard_link(outside.join("precious"), root.join("b")).unwrap();
        assert!(partial.write_at(1, 0, b"x").is_err());
        partial.discard().unwrap();
        assert_eq!(parent.names().len(), 0);
        assert_eq!(fs::read(outside.join("precious")).unwrap(), b"precious");
    }

    #[test]
    fn a_file_put_in_the_way_is_neither_written_nor_deleted() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a", "b"]);
        fs::write(partial.path().join("a"), "theirs").unwrap();
        let error = partial.write_at(0, 0, b"ours").unwrap_err();
        assert!(error.user_text().contains("didn’t put there"));
        partial.write_at(1, 0, b"ours").unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(partial.path()), ["a"]);
        assert_eq!(fs::read(partial.path().join("a")).unwrap(), b"theirs");
    }

    #[test]
    fn a_file_deleted_or_replaced_is_noticed_by_the_next_sync() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a", "b"]);
        let path = partial.path().join("a");
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        partial.sync().unwrap();

        fs::remove_file(&path).unwrap();
        for _ in 0..2 {
            // Still due after a failure.
            let error = partial.sync().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::FileNotFound);
        }
        fs::write(&path, "theirs").unwrap();
        assert!(partial.sync().is_err());
        partial.discard().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
    }

    // Which files are ours

    fn two_files(parent: &TestFolder) -> (FolderPartial, PathBuf, PathBuf) {
        let partial = create(parent, &["a", "b"]);
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let (a, b) = (partial.path().join("a"), partial.path().join("b"));
        (partial, a, b)
    }

    #[test]
    fn unwanted_deleted_then_user_file_there_is_spared() {
        let parent = TestFolder::new();
        let (partial, _, b) = two_files(&parent);
        partial.publish(&[1], any_size, save_nothing).unwrap();
        assert!(!b.exists());
        fs::write(&b, "the user's own").unwrap();
        assert!(partial.write_at(1, 0, b"XXXX").is_err());
        assert!(partial.set_size(1, 0).is_err());
        // Nor does it get in the way.
        partial.sync().unwrap();
        partial.publish(&[1], any_size, save_nothing).unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(partial.path()), ["b"]);
        assert_eq!(fs::read(&b).unwrap(), b"the user's own");
    }

    #[test]
    fn replaced_unwanted_spared_by_publish_is_spared_by_discard() {
        let parent = TestFolder::new();
        let (partial, _, b) = two_files(&parent);
        fs::rename(&b, partial.path().join("old b")).unwrap();
        fs::write(&b, "the user's own").unwrap();
        partial.publish(&[1], any_size, save_nothing).unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(partial.path()), ["b", "old b"]);
        assert_eq!(fs::read(&b).unwrap(), b"the user's own");
    }

    #[test]
    fn an_unwanted_file_can_be_wanted_again() {
        let parent = TestFolder::new();
        let (partial, _, b) = two_files(&parent);
        partial.publish(&[1], any_size, save_nothing).unwrap();
        partial.write_at(1, 0, b"again").unwrap();
        partial.sync().unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"again");
        partial.discard().unwrap();
        assert!(parent.names().is_empty());
    }

    #[test]
    fn after_a_restart_a_users_file_is_still_the_users() {
        const FILES: &[&str] = &["a", "b"];
        type Act = fn(&FolderPartial);
        let acts: [Act; 5] = [
            |partial| assert!(partial.write_at(1, 0, b"XXXX").is_err()),
            |partial| assert!(partial.size(1).is_err()),
            |partial| partial.sync().unwrap(),
            |partial| partial.discard().unwrap(),
            |partial| {
                partial.publish(&[1], any_size, save_nothing).unwrap();
            },
        ];
        for act in acts {
            let parent = TestFolder::new();
            let partial = create(&parent, FILES);
            partial.write_at(0, 0, b"a").unwrap();
            let b = partial.path().join("b");
            fs::write(&b, "the user's own").unwrap();
            assert!(partial.write_at(1, 0, b"XXXX").is_err());
            let partial = reopen(partial, FILES);
            act(&partial);
            assert_eq!(fs::read(&b).unwrap(), b"the user's own");
        }
    }

    #[test]
    fn a_file_made_after_the_last_save_is_known_by_its_mark() {
        const FILES: &[&str] = &["a", "sub/b", "c"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        let nothing = partial.saved_files().unwrap();
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let root = partial.path().to_owned();
        // A copy takes the mark along, and is still the user's.
        fs::copy(root.join("a"), root.join("c")).unwrap();
        assert!(disk::mark_of(&root.join("c")).is_some());

        let partial = reopen_with(partial, FILES, &nothing);
        partial.write_at(0, 1, b"a").unwrap();
        assert_eq!(partial.size(1).unwrap(), Some(1));
        assert!(partial.write_at(2, 0, b"c").is_err());
        partial.sync().unwrap();
        let saved = partial.saved_files().unwrap();
        assert!(matches!(
            saved[..],
            [
                SavedFile::Known(_),
                SavedFile::Known(_),
                SavedFile::NotWritten
            ]
        ));
        // Exchanged by the user: neither is the file it is named as.
        drop(partial);
        fs::rename(root.join("a"), root.join("x")).unwrap();
        fs::rename(root.join("sub").join("b"), root.join("a")).unwrap();
        fs::rename(root.join("x"), root.join("sub").join("b")).unwrap();
        let identity = identity_of(&root).unwrap();
        let partial = FolderPartial::open(&root, &identity, paths(FILES), &nothing).unwrap();
        partial.discard().unwrap();
        assert_eq!(names_in(&root), ["a", "c", "sub"]);
    }

    #[test]
    fn finished_files_have_no_mark_and_are_known_by_what_was_saved() {
        const FILES: &[&str] = &["a", "sub/b"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let mut saved = Vec::new();
        partial
            .publish(&[], any_size, |root, files| {
                assert!(disk::mark_of(&root.join("a")).is_some());
                saved = files.to_vec();
                Ok(())
            })
            .unwrap();
        for file in ["a", r"sub\b"] {
            assert_eq!(disk::mark_of(&partial.path().join(file)), None);
        }
        let partial = reopen_with(partial, FILES, &saved);
        partial.discard().unwrap();
        assert!(parent.names().is_empty());
    }

    #[test]
    fn a_short_name_never_passes_for_another_file() {
        const FILES: &[&str] = &["Long File Name.txt", "LONGFI~1.TXT"];
        for saved in [None, Some([SavedFile::NotWritten; 2])] {
            let parent = TestFolder::new();
            let partial = create(&parent, FILES);
            partial.write_at(0, 0, b"first").unwrap();
            let has_short_names = partial.path().join(FILES[1]).exists();
            let saved = saved.map_or_else(|| partial.saved_files().unwrap(), Vec::from);
            let partial = reopen_with(partial, FILES, &saved);
            assert_eq!(partial.write_at(1, 0, b"SECOND").is_err(), has_short_names);
            assert_eq!(fs::read(partial.path().join(FILES[0])).unwrap(), b"first");
        }
        // Nor from a record that only says both were written, or that both are one file.
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"first").unwrap();
        if !partial.path().join(FILES[1]).exists() {
            return;
        }
        let known = partial.saved_files().unwrap()[0];
        let partial = reopen_with(partial, FILES, &[SavedFile::Written; 2]);
        partial.write_at(0, 0, b"First").unwrap();
        assert!(partial.write_at(1, 0, b"SECOND").is_err());
        let partial = reopen_with(partial, FILES, &[known; 2]);
        assert!(partial.write_at(1, 0, b"SECOND").is_err());
        assert_eq!(fs::read(partial.path().join(FILES[0])).unwrap(), b"First");
    }

    #[test]
    fn a_saved_list_that_does_not_fit_is_refused() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a"]);
        let (root, identity) = (partial.path().to_owned(), *partial.identity());
        drop(partial);
        for count in [0, 2] {
            let saved = vec![SavedFile::Written; count];
            assert!(FolderPartial::open(&root, &identity, paths(&["a"]), &saved).is_err());
        }
    }

    #[test]
    fn a_folder_is_open_only_once() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a"]);
        let (root, identity) = (partial.path().to_owned(), *partial.identity());
        let open = || FolderPartial::open(&root, &identity, paths(&["a"]), &[SavedFile::Written]);
        assert!(open().unwrap_err().user_text().contains("another copy"));
        partial.publish(&[], any_size, save_nothing).unwrap();
        assert!(open().is_err());
        drop(partial);
        assert!(open().is_ok());
    }

    #[test]
    fn a_synced_file_that_is_gone_is_noticed_without_writing_to_it_again() {
        let ways: [fn(&Path); 3] = [
            |a| fs::remove_file(a).unwrap(),
            |a| fs::rename(a, a.with_file_name("moved")).unwrap(),
            |a| {
                fs::remove_file(a).unwrap();
                fs::write(a, "a").unwrap();
            },
        ];
        for (way, lose) in ways.into_iter().enumerate() {
            for restart in [false, true] {
                let parent = TestFolder::new();
                let (mut partial, a, _) = two_files(&parent);
                partial.sync().unwrap();
                lose(&a);
                if restart {
                    partial = reopen(partial, &["a", "b"]);
                }
                partial.write_at(1, 1, b"b").unwrap();
                match partial.size(0) {
                    Ok(size) => assert!(size.is_none() && way < 2),
                    Err(_) => assert_eq!(way, 2),
                }
                for _ in 0..2 {
                    assert_eq!(partial.sync().unwrap_err().kind(), ErrorKind::FileNotFound);
                    let error = partial
                        .publish(&[], any_size, |_, _| panic!("not finished"))
                        .unwrap_err();
                    assert_eq!(error.kind(), ErrorKind::FileNotFound);
                }
                // Written anew only once that was asked for, and never over a user's.
                assert!(!restart || partial.write_at(0, 0, b"A").is_err());
                partial.start_over(0).unwrap();
                assert_eq!(partial.write_at(0, 0, b"A").is_ok(), way < 2);
                assert_eq!(partial.start_over(0).is_ok(), way == 2);
                partial.publish(&[], any_size, save_nothing).unwrap();
            }
        }
    }

    #[test]
    fn a_file_of_another_size_or_never_written_is_not_published() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a", "b", "c"]);
        partial.write_at(0, 0, b"abc").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let publish = |unwanted: &[usize], sizes: [Option<u64>; 3]| {
            let result = partial.publish(unwanted, |index| sizes[index], save_nothing);
            result.map_err(|error| error.kind())
        };
        let sizes = [Some(3), Some(1), None];
        assert_eq!(
            publish(&[], [Some(4), Some(1), None]),
            Err(ErrorKind::SizeMismatch)
        );
        assert_eq!(
            publish(&[], [Some(3), Some(1), Some(0)]),
            Err(ErrorKind::FileNotFound)
        );
        assert!(publish(&[], sizes).is_ok());
        assert!(publish(&[1, 2], [Some(3), Some(9), Some(9)]).is_ok());
        assert_eq!(names_in(partial.path()), ["a"]);
    }

    #[test]
    fn second_sync_at_once_waits_or_fails_too() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["sub/a"]);
        partial.write_at(0, 0, b"data").unwrap();
        // Opened with the right to delete, which holding the folder doesn't share.
        let block = fs::OpenOptions::new()
            .access_mode(0x0001_0000)
            .custom_flags(0x0200_0000)
            .open(partial.path().join("sub"))
            .unwrap();
        thread::scope(|scope| {
            let first = scope.spawn(|| partial.sync());
            thread::sleep(Duration::from_millis(300));
            assert!(partial.sync().is_err());
            assert!(first.join().unwrap().is_err());
        });
        drop(block);
        partial.sync().unwrap();
    }

    #[test]
    fn a_reopened_folder_has_every_file_to_flush() {
        const FILES: &[&str] = &["a", "b", "never"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        let partial = reopen(partial, FILES);
        let due = || partial.gate.enter(|files| Ok(lock(&files.unsynced).len()));
        assert_eq!(due(), Ok(3));
        partial.sync().unwrap();
        assert_eq!(due(), Ok(0));
    }

    #[test]
    fn an_imported_file_named_as_a_device_is_an_ordinary_file() {
        let parent = TestFolder::new();
        let names = ["CONIN$", "com1 .d/CON .txt"];
        let files: Vec<_> = names
            .iter()
            .map(|path| RelativePath::parse_imported(path).unwrap())
            .collect();
        let name = SafeFileName::new("old");
        let partial = FolderPartial::create(parent.path(), &name, files).unwrap();
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        partial.publish(&[], |_| Some(1), save_nothing).unwrap();
        assert_eq!(names_in(partial.path()), ["CONIN$", "com1 .d"]);
        partial.discard().unwrap();
        assert!(parent.names().is_empty());
    }

    #[test]
    fn a_folder_that_is_gone_or_another_is_not_used() {
        const FILES: &[&str] = &["a"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        let (root, identity) = (partial.path().to_owned(), *partial.identity());
        let partial = reopen(partial, FILES);
        fs::rename(&root, parent.join("moved")).unwrap();
        let gone = |error: Error| assert_eq!(error.kind(), ErrorKind::FileNotFound);
        gone(partial.check().unwrap_err());
        gone(partial.size(0).unwrap_err());
        gone(partial.write_at(0, 0, b"x").unwrap_err());
        // A new folder with the old name, and a file named like ours.
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "theirs").unwrap();
        gone(partial.check().unwrap_err());
        let nothing = [SavedFile::NotWritten];
        gone(FolderPartial::open(&root, &identity, paths(FILES), &nothing).unwrap_err());
        partial.discard().unwrap();
        assert_eq!(fs::read(root.join("a")).unwrap(), b"theirs");
        assert_eq!(fs::read(parent.join("moved").join("a")).unwrap(), b"a");
    }

    #[test]
    fn a_delete_held_up_is_tried_again() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a"]);
        partial.write_at(0, 0, b"a").unwrap();
        let scanning = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(partial.path().join("a"))
            .unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(400));
                drop(scanning);
            });
            partial.discard().unwrap();
        });
        assert!(parent.names().is_empty());
    }

    #[test]
    fn the_recycle_bin_gets_only_files_that_are_there_and_ours() {
        const FILES: &[&str] = &["a", "sub/b", "sub/gone"];
        let parent = TestFolder::new();
        let partial = create(&parent, FILES);
        partial.write_at(0, 0, b"a").unwrap();
        partial.write_at(1, 0, b"b").unwrap();
        partial.publish(&[], any_size, save_nothing).unwrap();
        let (root, identity) = (partial.path().to_owned(), *partial.identity());
        fs::write(root.join("personal.txt"), "").unwrap();

        let found = owned_files(&root, Some(&identity), paths(FILES)).unwrap();
        assert_eq!(found, [root.join("a"), root.join(r"sub\b")]);
        for file in found {
            fs::remove_file(file).unwrap();
        }
        remove_empty_folders(&root, Some(&identity), paths(FILES)).unwrap();
        assert_eq!(names_in(&root), ["personal.txt"]);
        let error = owned_files(&root, None, Vec::new()).unwrap_err();
        assert!(
            error
                .user_text()
                .starts_with("Multi Streams can’t identify")
        );
    }

    #[test]
    fn many_threads_fill_more_files_than_stay_open() {
        const FILES: usize = 600;
        const THREADS: usize = 16;
        const PIECES: usize = 4;
        let parent = TestFolder::new();
        let names: Vec<String> = (0..FILES).map(|i| format!("{}/{i}.bin", i % 7)).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let partial = create(&parent, &names);
        let start = Barrier::new(THREADS);
        // Every piece of every file, in a different order for each thread, each one written by
        // two of them.
        thread::scope(|scope| {
            for thread in 0..THREADS {
                let (partial, start) = (&partial, &start);
                scope.spawn(move || {
                    let mut random = Random(thread as u64 / 2);
                    start.wait();
                    let mut work: Vec<_> = (0..FILES * PIECES)
                        .filter(|piece| piece % (THREADS / 2) == thread / 2)
                        .collect();
                    while !work.is_empty() {
                        let piece = work.swap_remove(random.below(work.len() as u64) as usize);
                        let (index, part) = (piece / PIECES, piece % PIECES);
                        let data = [(index % 251) as u8, part as u8, 7];
                        partial.write_at(index, part as u64 * 3, &data).unwrap();
                        if random.below(200) == 0 {
                            partial.sync().unwrap();
                        }
                    }
                });
            }
        });
        partial.publish(&[], any_size, save_nothing).unwrap();
        for (index, name) in names.iter().enumerate() {
            let expected: Vec<u8> = (0..PIECES)
                .flat_map(|part| [(index % 251) as u8, part as u8, 7])
                .collect();
            assert_eq!(fs::read(partial.path().join(name)).unwrap(), expected);
        }
        partial.discard().unwrap();
        assert!(parent.names().is_empty());
    }

    #[test]
    fn a_number_that_is_not_a_file_is_an_error() {
        let parent = TestFolder::new();
        let partial = create(&parent, &["a"]);
        for index in [1, usize::MAX] {
            assert!(partial.write_at(index, 0, b"x").is_err());
            assert!(partial.read_at(index, 0, &mut [0]).is_err());
            assert!(partial.publish(&[index], any_size, save_nothing).is_err());
            assert!(partial.size(index).is_err());
            assert!(partial.start_over(index).is_err());
        }
        assert!(partial.write_at(0, u64::MAX, b"x").is_err());
        assert!(partial.set_size(0, u64::MAX).is_err());
        let name = SafeFileName::new("x");
        assert!(FolderPartial::create(parent.path(), &name, Vec::new()).is_err());
        assert_eq!(parent.names(), ["Show.S01"]);
    }
}
