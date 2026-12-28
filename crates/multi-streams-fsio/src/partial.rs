//! One file being downloaded.
//!
//! It is written as `<name>.multi` beside where it will end up, which reserves the name: until the
//! download is complete, nothing shows under the name itself. Publishing is a rename, so it needs
//! no second copy's worth of room. A torrent's single file is written in place instead.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::identity::FileIdentity;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

use crate::claim::{claim, must_be_absolute};
use crate::disk::{self, Info};
use crate::gate::{Gate, not_open};
use crate::identity::identity_of;
use crate::names::{CandidateNames, NameUse, PARTIAL_SUFFIX, SafeFileName};
use crate::win;

/// Windows does one thing at a time with each handle, so one slow write would hold up every other
/// stream's.
const HANDLES: usize = 8;

/// A download's file until it is published. Dropping it closes the file and leaves it on the disk.
pub struct PartialFile {
    path: PathBuf,
    identity: FileIdentity,
    place: Place,
    gate: Gate<Handles>,
}

enum Place {
    /// At `<name>.multi`, to be renamed.
    Staged { folder: PathBuf, name: SafeFileName },
    /// Already under its own name.
    Final,
}

struct Handles {
    files: Vec<File>,
    next: AtomicUsize,
    /// Nothing else of ours can have the file open meanwhile, and write into it once published.
    _alone: OwnedHandle,
}

impl Handles {
    fn open(path: &Path, seen: &Info) -> io::Result<Self> {
        let alone = disk::hold_alone(&seen.identity)?;
        let files = (0..HANDLES)
            .map(|_| disk::open_seen(path, disk::READ_WRITE, seen))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            files,
            next: AtomicUsize::new(0),
            _alone: alone,
        })
    }

    fn any(&self) -> io::Result<&File> {
        let next = self.next.fetch_add(1, Ordering::Relaxed);
        self.files
            .get(next % HANDLES)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

impl PartialFile {
    /// Reserves `name` in `folder`, or the first free `name (1)`, `name (2)`…, by creating its
    /// partial file. An existing partial file keeps its name reserved, after a restart too.
    pub fn reserve(folder: &Path, name: &SafeFileName) -> Result<Self, Error> {
        let (_, (path, seen, handles)) = claim(folder, name, NameUse::PartialFile, |last| {
            let mut path = last.as_os_str().to_owned();
            path.push(PARTIAL_SUFFIX);
            let path = PathBuf::from(path);
            let (seen, handles) = create(&path)?;
            // Another program may have taken the final name since it was looked at.
            match disk::exists(last) {
                Ok(false) => Ok(Some((path, seen, handles))),
                taken => {
                    disk::delete_seen(&path, &seen)?;
                    taken.map(|_| None)
                }
            }
        })?;
        Ok(Self {
            place: staged_place(&path)?,
            path,
            identity: seen.identity,
            gate: Gate::new(handles),
        })
    }

    /// Takes `name` in `folder`, or the first free numbered one, for a file that is written under
    /// its own name from the start.
    pub fn reserve_in_place(folder: &Path, name: &SafeFileName) -> Result<Self, Error> {
        let (path, (seen, handles)) =
            claim(folder, name, NameUse::File, |path| create(path).map(Some))?;
        Ok(Self {
            path,
            identity: seen.identity,
            place: Place::Final,
            gate: Gate::new(handles),
        })
    }

    /// Opens the partial file of a saved download: only if it is still the same file.
    ///
    /// Fails with [`ErrorKind::FileNotFound`] if it is gone or another has its name. For a record
    /// that has no identity saved, use [`identity_of`] once it is known to be ours.
    ///
    /// Fails too while it is open already, here or in another copy of the app.
    pub fn open(path: &Path, identity: &FileIdentity) -> Result<Self, Error> {
        Self::open_at(path, identity, staged_place(path)?)
    }

    /// As [`Self::open`], for a file from [`Self::reserve_in_place`].
    pub fn open_in_place(path: &Path, identity: &FileIdentity) -> Result<Self, Error> {
        must_be_absolute(path)?;
        Self::open_at(path, identity, Place::Final)
    }

    fn open_at(path: &Path, identity: &FileIdentity, place: Place) -> Result<Self, Error> {
        let handles = find(path, identity)
            .and_then(|seen| Handles::open(path, &seen))
            .map_err(|error| Error::from_disk(&error))?;
        Ok(Self {
            path: path.to_owned(),
            identity: *identity,
            place,
            gate: Gate::new(handles),
        })
    }

    /// Where the file is until it is published.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Save it with the download: it is what proves the file ours after a restart.
    pub fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    /// The name reserved for the finished file. Publishing may have to pick another.
    pub fn destination(&self) -> PathBuf {
        match &self.place {
            Place::Staged { folder, name } => folder.join(name),
            Place::Final => self.path.clone(),
        }
    }

    /// Writes all of `data` at `offset`. Any number of threads may write at once, even over the
    /// same bytes. Once this returns, a crash of the app can't lose them, though only
    /// [`Self::sync`] saves them from a power cut.
    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.gate
            .enter(|handles| disk::write_all_at(handles.any()?, offset, data))
    }

    /// Fills `buffer` from `offset`; how many bytes there were before the file's end. What hasn't
    /// been written reads as zeros.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        self.gate
            .enter(|handles| disk::read_at(handles.any()?, offset, buffer))
    }

    /// Empties the file, for a download that starts over from its first byte. What is written next
    /// may be shorter than what was there, and nothing of that may stay behind it.
    pub fn empty(&self) -> Result<(), Error> {
        self.gate.enter(|handles| handles.any()?.set_len(0))
    }

    /// Puts everything written so far on the disk itself. Take the state to save before calling
    /// this, so that it never claims more than was made safe.
    ///
    /// Fails if the file has been deleted or replaced, which writing alone doesn't notice.
    pub fn sync(&self) -> Result<(), Error> {
        self.gate.enter(|_| {
            // Its own handle, so that no write waits for the flush.
            let seen = find(&self.path, &self.identity)?;
            disk::open_seen(&self.path, disk::READ_WRITE, &seen)?.sync_all()
        })
    }

    /// Up to the furthest byte written. Fails if the file has been deleted or replaced.
    pub fn size(&self) -> Result<u64, Error> {
        self.gate
            .enter(|_| Ok(find(&self.path, &self.identity)?.size))
    }

    /// Puts the finished file under its own name, or the first free numbered one, and returns
    /// where it is. Never replaces anything. Waits for writes under way; later ones fail.
    ///
    /// `before` gets each path about to be tried and must save it, with [`Self::identity`],
    /// before returning: after a crash, [`was_published`] then tells whether the rename was done.
    /// If it fails, nothing is renamed and its error is returned. It must not use this file.
    ///
    /// `expected` is the size the file must have, if known. After an error the file is still
    /// where it was, open, and publishing can be tried again. One written in place stays as it
    /// is, and stays open.
    pub fn publish(
        &self,
        expected: Option<u64>,
        mut before: impl FnMut(&Path) -> Result<(), Error>,
    ) -> Result<PathBuf, Error> {
        let taken = self.gate.take()?.ok_or_else(not_open)?;
        let from_disk = |error: io::Error| Error::from_disk(&error);
        let seen = find(&self.path, &self.identity).map_err(from_disk)?;
        let access = disk::READ_WRITE | disk::REMOVE;
        let file = disk::open_seen(&self.path, access, &seen).map_err(from_disk)?;
        let size = file.metadata().map_err(from_disk)?.len();
        if expected.is_some_and(|expected| expected != size) {
            return Err(Error::new(
                ErrorKind::SizeMismatch,
                "Download file size does not match the expected size",
            ));
        }
        // Before it has its name, so that it is never seen under that without the mark, whatever
        // comes in between.
        disk::mark_as_downloaded(&self.path);
        file.sync_all().map_err(from_disk)?;

        let Place::Staged { folder, name } = &self.place else {
            before(&self.path)?;
            return Ok(self.path.clone());
        };
        for name in CandidateNames::new(name.clone(), NameUse::File).iter() {
            let path = folder.join(&name);
            let partial = folder.join(name + PARTIAL_SUFFIX);
            if disk::exists(&path).map_err(from_disk)?
                // Reserved by another download.
                || (partial != self.path && disk::exists(&partial).map_err(from_disk)?)
            {
                continue;
            }
            before(&path)?;
            let renamed = disk::while_held(|| win::rename_no_replace(&file, &path));
            match renamed {
                Ok(()) => {}
                // A server can do it and lose the answer.
                Err(_) if self.is_at(&path) && !self.is_at(&self.path) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(from_disk(error)),
            }
            // Makes the new name safe from a power cut too. The file is in place either way.
            let _ = file.sync_all();
            taken.finish();
            return Ok(path);
        }
        Err(Error::other(
            "Could not find an unused file name for this download",
        ))
    }

    fn is_at(&self, path: &Path) -> bool {
        identity_of(path).is_ok_and(|identity| identity == self.identity)
    }

    /// Deletes the file, and only this file: another that has taken its name is left alone, and so
    /// is this one if it was moved. Waits for writes under way; later ones fail.
    ///
    /// Does nothing once a staged file is published. A file written in place is deleted even then.
    /// Fails if its drive isn't connected, as the file is then still on it.
    pub fn discard(&self) -> Result<(), Error> {
        let Some(taken) = self.gate.take()? else {
            return Ok(());
        };
        let deleted =
            find(&self.path, &self.identity).and_then(|seen| disk::delete_seen(&self.path, &seen));
        match deleted {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(Error::from_disk(&error));
            }
            Err(_) if !disk::drive_is_there(&self.path) => {
                return Err(Error::from_disk(&disk::drive_is_gone()));
            }
            _ => {}
        }
        taken.finish();
        Ok(())
    }
}

impl fmt::Debug for PartialFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartialFile")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

fn create(path: &Path) -> io::Result<(Info, Handles)> {
    create_with(path, Info::of)
}

fn create_with(
    path: &Path,
    info: impl FnOnce(&File) -> io::Result<Info>,
) -> io::Result<(Info, Handles)> {
    // With the right to delete it again. This handle is soon closed, so it is in nobody's way.
    let file = OpenOptions::new()
        .write(true)
        .access_mode(disk::READ_WRITE | disk::REMOVE)
        .create_new(true)
        .open(path)?;
    // Without this, a write far into the file has Windows fill everything before it with zeros
    // first. Only a matter of speed: a drive that can't do it is used as it is.
    win::set_sparse(&file);
    let seen = match info(&file) {
        Ok(seen) => seen,
        Err(error) => {
            // A drive that can't tell its files apart. The empty file would keep the name reserved.
            // By its handle, as there is nothing to tell by that the path still leads to it.
            let _ = win::delete(&file);
            return Err(error);
        }
    };
    match Handles::open(path, &seen) {
        Ok(handles) => Ok((seen, handles)),
        Err(error) => {
            // Leave nothing behind. It has only just been made, and is empty.
            let _ = disk::delete_seen(path, &seen);
            Err(error)
        }
    }
}

/// The file at `path`, if it is the one meant.
fn find(path: &Path, identity: &FileIdentity) -> io::Result<Info> {
    let seen = disk::look(path)?;
    if seen.identity != *identity || seen.is_folder() || seen.is_link() {
        return Err(disk::replaced());
    }
    Ok(seen)
}

/// Where a partial file goes when it is complete. Refuses anything not named as one.
fn staged_place(path: &Path) -> Result<Place, Error> {
    must_be_absolute(path)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(PARTIAL_SUFFIX))
        .filter(|name| !name.is_empty());
    match (path.parent(), name) {
        (Some(folder), Some(name)) => Ok(Place::Staged {
            folder: folder.to_owned(),
            name: SafeFileName::new(name),
        }),
        _ => Err(Error::new(
            ErrorKind::InvalidRequest,
            "This isn’t a partial download file.",
        )),
    }
}

/// Whether a download interrupted while it was published had got there: `path` and `identity` as
/// saved before the rename, and the size the finished file must have, if known.
pub fn was_published(
    path: &Path,
    identity: &FileIdentity,
    expected: Option<u64>,
) -> Result<bool, Error> {
    match find(path, identity) {
        Ok(seen) => Ok(expected.is_none_or(|expected| expected == seen.size)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::from_disk(&error)),
    }
}

/// Whether any program, such as the original app, has the file open for writing. Ask before taking
/// over a file of its: it doesn't know the rule that keeps two copies of this app apart.
pub fn is_being_written(path: &Path) -> Result<bool, Error> {
    let alone = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path);
    match alone {
        Ok(_) => Ok(false),
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(true),
        Err(error) => Err(Error::from_disk(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;
    use multi_streams_testkit::folder::{TestFolder, junction};
    use std::fs;
    use std::os::windows::fs::MetadataExt;
    use std::process::Command;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::{Duration, Instant};

    const LENGTH: usize = 1000;
    /// Reading and writing, but not renaming or deleting, as many antivirus programs open files.
    const SHARE_READ_WRITE: u32 = 3;

    fn bytes(from: usize, to: usize) -> Vec<u8> {
        (from..to).map(|at| (at % 251) as u8).collect()
    }

    fn reserve(folder: &TestFolder, name: &str) -> PartialFile {
        PartialFile::reserve(folder.path(), &SafeFileName::new(name)).unwrap()
    }

    fn read(file: &PartialFile, offset: u64, length: usize) -> Vec<u8> {
        let mut buffer = vec![0xAA; length];
        let count = file.read_at(offset, &mut buffer).unwrap();
        buffer.truncate(count);
        buffer
    }

    fn save_nothing(_: &Path) -> Result<(), Error> {
        Ok(())
    }

    /// Fails if anything still has the file open.
    fn assert_closed(path: &Path) {
        let alone = OpenOptions::new().read(true).share_mode(0).open(path);
        assert!(alone.is_ok(), "{alone:?}");
    }

    // The disk cases of e2e/blockProgress.spec.ts

    #[test]
    fn only_the_multi_streams_file_is_visible_until_completion_and_it_reserves_the_name() {
        let folder = TestFolder::new();
        let first = reserve(&folder, "result.bin");
        let second = reserve(&folder, "result.bin");
        assert_eq!(first.destination(), folder.join("result.bin"));
        assert_eq!(second.destination(), folder.join("result (1).bin"));
        assert_eq!(first.size().unwrap(), 0);
        assert_eq!(second.size().unwrap(), 0);
        assert_eq!(folder.names(), ["result (1).bin.multi", "result.bin.multi"]);
    }

    #[test]
    fn a_long_name_with_a_dot_early_in_it_is_shortened_not_refused() {
        let folder = TestFolder::new();
        let name_of = |file: &PartialFile| {
            let path = file.destination();
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        for name in [
            format!(
                "St. Louis Cardinals vs Chicago Cubs full game replay {}",
                "x".repeat(200)
            ),
            format!("1. {}", "漢".repeat(85)),
        ] {
            let first = name_of(&reserve(&folder, &name));
            let second = name_of(&reserve(&folder, &name));
            assert!(first.len() + PARTIAL_SUFFIX.len() <= 255);
            assert_eq!(second, format!("{first} (1)"));
            assert!(name.starts_with(&first));
        }
        // A real extension still stays last.
        let video = name_of(&reserve(&folder, &format!("{}.mkv", "a".repeat(300))));
        let stem = video.strip_suffix(".mkv").unwrap();
        assert!(!stem.is_empty() && stem.bytes().all(|b| b == b'a'));
    }

    #[test]
    fn out_of_order_ranges_and_a_racing_hedge_produce_one_exact_file() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "result.bin");
        // A later block lands first; then a primary and a hedge that began further in write over
        // the same range at once, the same bytes in whichever order the disk takes them.
        file.write_at(500, &bytes(500, LENGTH)).unwrap();
        let start = Barrier::new(2);
        thread::scope(|scope| {
            for (from, to) in [(0, 600), (400, 600)] {
                let (file, start) = (&file, &start);
                scope.spawn(move || {
                    start.wait();
                    file.write_at(from as u64, &bytes(from, to)).unwrap();
                });
            }
        });
        assert_eq!(read(&file, 390, 20), bytes(390, 410));
        assert_eq!(fs::read(file.path()).unwrap(), bytes(0, LENGTH));
        let published = file.publish(Some(LENGTH as u64), save_nothing).unwrap();
        assert_eq!(published, folder.join("result.bin"));
        file.discard().unwrap();
        assert_eq!(fs::read(&published).unwrap(), bytes(0, LENGTH));
        assert_eq!(folder.names(), ["result.bin"]);
    }

    #[test]
    fn a_finished_file_says_that_it_came_from_the_internet() {
        let zone_of = |path: &Path| {
            let mut stream = path.as_os_str().to_owned();
            stream.push(":Zone.Identifier");
            fs::read_to_string(stream)
        };
        const ZONE: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";
        let folder = TestFolder::new();
        let file = reserve(&folder, "setup.exe");
        file.write_at(0, b"MZ").unwrap();
        let published = file
            .publish(Some(2), |_| {
                // So that a crash right after the rename changes nothing about it.
                assert_eq!(zone_of(file.path()).unwrap(), ZONE);
                Ok(())
            })
            .unwrap();
        assert_eq!(zone_of(&published).unwrap(), ZONE);
        assert_eq!(fs::read(&published).unwrap(), b"MZ");
        assert_eq!(identity_of(&published).unwrap(), *file.identity());
        assert!(was_published(&published, file.identity(), Some(2)).unwrap());
        assert_eq!(folder.names(), ["setup.exe"]);
    }

    #[test]
    fn publishing_does_not_replace_a_final_file_created_during_the_download() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "result.bin");
        file.write_at(0, &bytes(0, LENGTH)).unwrap();
        let destination = folder.join("result.bin");
        fs::write(&destination, "someone else owns this name").unwrap();

        let published = file.publish(Some(LENGTH as u64), save_nothing).unwrap();
        assert_eq!(published, folder.join("result (1).bin"));
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"someone else owns this name"
        );
        assert_eq!(fs::read(&published).unwrap(), bytes(0, LENGTH));
        file.discard().unwrap();
        assert_eq!(folder.names(), ["result (1).bin", "result.bin"]);
    }

    // e2e/disk.spec.ts

    #[test]
    fn a_file_that_fits_once_but_not_twice_completes_on_the_destination_volume() {
        // Without a small drive to fill: the finished file is the staging file itself, so there
        // is never a second copy.
        let folder = TestFolder::new();
        let file = reserve(&folder, "big.bin");
        file.write_at(0, &bytes(0, 1 << 20)).unwrap();
        let published = file
            .publish(None, |_| {
                assert_eq!(folder.names(), ["big.bin.multi"]);
                Ok(())
            })
            .unwrap();
        assert_eq!(identity_of(&published).unwrap(), *file.identity());
        assert_eq!(folder.names(), ["big.bin"]);
    }

    #[test]
    fn destination_folder_deleted_mid_download_error_nothing_left() {
        let folder = TestFolder::new();
        let destination = folder.join("dest");
        let file = PartialFile::reserve(&destination, &SafeFileName::new("a.bin")).unwrap();
        file.write_at(0, b"abc").unwrap();
        fs::remove_dir_all(&destination).unwrap();
        // Writes can go on into the deleted file. Whatever counts on them being there can't.
        let _ = file.write_at(3, b"def");
        for error in [
            file.sync().unwrap_err(),
            file.size().unwrap_err(),
            file.publish(None, |_| panic!("nothing to publish"))
                .unwrap_err(),
        ] {
            assert_eq!(error.kind(), ErrorKind::FileNotFound, "{error}");
        }
        file.discard().unwrap();
        assert!(folder.names().is_empty());
    }

    #[test]
    fn read_only_destination_folder_refused_and_nothing_left() {
        let folder = TestFolder::new();
        let destination = folder.join("dest");
        fs::create_dir(&destination).unwrap();
        let icacls = |args: &[&str]| {
            let output = Command::new("icacls")
                .arg(&destination)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        // Nobody may create files or folders in this one folder.
        icacls(&["/deny", "*S-1-1-0:(WD,AD)"]);
        let started = Instant::now();
        let refused = PartialFile::reserve(&destination, &SafeFileName::new("a.bin"));
        let took = started.elapsed();
        icacls(&["/remove:d", "*S-1-1-0"]);
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);
    }

    // New

    #[test]
    fn a_new_partial_file_is_sparse() {
        let folder = TestFolder::new();
        for file in [
            reserve(&folder, "a"),
            PartialFile::reserve_in_place(folder.path(), &SafeFileName::new("b")).unwrap(),
        ] {
            let attributes = fs::metadata(file.path()).unwrap().file_attributes();
            assert_ne!(attributes & 0x200, 0);
        }
    }

    #[test]
    fn a_name_in_use_by_anything_is_passed_over() {
        let folder = TestFolder::new();
        let elsewhere = TestFolder::new();
        fs::write(folder.join("A.TXT"), "").unwrap();
        fs::create_dir(folder.join("a (1).txt")).unwrap();
        fs::create_dir(folder.join("a (2).txt.multi")).unwrap();
        // A link that leads nowhere is still in the way.
        let nowhere = elsewhere.join("gone");
        fs::create_dir(&nowhere).unwrap();
        junction(&folder.join("a (3).txt"), &nowhere);
        junction(&folder.join("a (4).txt.multi"), &nowhere);
        fs::remove_dir(&nowhere).unwrap();
        let file = reserve(&folder, "a.txt");
        assert_eq!(file.destination(), folder.join("a (5).txt"));
        assert!(elsewhere.names().is_empty());
    }

    #[test]
    fn threads_reserving_one_name_each_get_their_own() {
        let folder = TestFolder::new();
        let start = Barrier::new(16);
        let mut paths: Vec<PathBuf> = thread::scope(|scope| {
            let threads: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let file = reserve(&folder, "same.bin");
                        file.write_at(0, b"x").unwrap();
                        file.publish(Some(1), save_nothing).unwrap()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 16);
        assert_eq!(folder.names().len(), 16);
    }

    #[test]
    fn a_hundred_and_twenty_eight_streams_write_one_exact_file() {
        const STREAMS: usize = 128;
        const BLOCK: usize = 64 * 1024;
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.bin");
        let whole = bytes(0, STREAMS * BLOCK);
        thread::scope(|scope| {
            for stream in 0..STREAMS {
                let (file, whole) = (&file, &whole);
                scope.spawn(move || {
                    let mut random = Random(stream as u64);
                    let end = (stream + 1) * BLOCK;
                    let mut at = stream * BLOCK;
                    while at < end {
                        let next = end.min(at + random.within(1, 9_000) as usize);
                        file.write_at(at as u64, &whole[at..next]).unwrap();
                        at = next;
                        if random.below(20) == 0 {
                            file.sync().unwrap();
                        }
                    }
                });
            }
        });
        let published = file
            .publish(Some(whole.len() as u64), save_nothing)
            .unwrap();
        assert!(fs::read(published).unwrap() == whole);
    }

    #[test]
    fn a_name_taken_after_it_was_saved_is_never_replaced() {
        // The moment between the save and the rename, where the original could overwrite.
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.write_at(0, b"ours").unwrap();
        let mut tried = Vec::new();
        let published = file
            .publish(Some(4), |path| {
                assert!(!path.exists());
                assert!(folder.join("a.txt.multi").exists());
                match tried.len() {
                    0 => fs::write(path, "theirs").unwrap(),
                    1 => fs::create_dir(path).unwrap(),
                    2 => junction(path, folder.path()),
                    _ => {}
                }
                tried.push(path.to_owned());
                Ok(())
            })
            .unwrap();
        let expected = ["a.txt", "a (1).txt", "a (2).txt", "a (3).txt"];
        assert_eq!(tried, expected.map(|name| folder.join(name)));
        assert_eq!(published, folder.join("a (3).txt"));
        assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"theirs");
        assert_eq!(fs::read(published).unwrap(), b"ours");
    }

    #[test]
    fn a_numbered_name_another_download_has_reserved_is_passed_over() {
        let folder = TestFolder::new();
        let first = reserve(&folder, "a.txt");
        let second = reserve(&folder, "a.txt");
        fs::write(folder.join("a.txt"), "theirs").unwrap();
        let published = first.publish(None, save_nothing).unwrap();
        assert_eq!(published, folder.join("a (2).txt"));
        let published = second.publish(None, save_nothing).unwrap();
        assert_eq!(published, folder.join("a (1).txt"));
    }

    #[test]
    fn a_failed_save_stops_the_rename_and_it_can_be_tried_again() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.write_at(0, b"ab").unwrap();
        let error = file
            .publish(Some(2), |_| Err(Error::other("the record can’t be saved")))
            .unwrap_err();
        assert_eq!(error.user_text(), "the record can’t be saved");
        assert_eq!(folder.names(), ["a.txt.multi"]);
        file.write_at(2, b"c").unwrap();

        let error = file.publish(Some(2), save_nothing).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::SizeMismatch);
        file.publish(Some(3), save_nothing).unwrap();
        assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"abc");
    }

    #[test]
    fn a_panic_while_publishing_leaves_the_file_usable() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            file.publish(None, |_| panic!("on purpose"))
        }));
        assert!(result.is_err());
        file.write_at(0, b"a").unwrap();
        file.discard().unwrap();
        assert!(folder.names().is_empty());
    }

    #[test]
    fn using_the_file_from_the_callback_is_refused_and_does_not_hang() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.publish(None, |_| {
            assert!(file.write_at(0, b"x").is_err());
            assert!(file.sync().is_err());
            assert!(file.discard().is_err());
            assert!(file.publish(None, save_nothing).is_err());
            Ok(())
        })
        .unwrap();
        assert_eq!(folder.names(), ["a.txt"]);
    }

    #[test]
    fn after_publishing_nothing_can_be_written_and_the_file_is_closed() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.write_at(0, b"abc").unwrap();
        let published = file.publish(Some(3), save_nothing).unwrap();
        assert_closed(&published);
        assert!(file.write_at(0, b"x").is_err());
        assert!(file.read_at(0, &mut [0]).is_err());
        assert!(file.publish(None, save_nothing).is_err());
        // Another download may have the partial file's name by now.
        fs::rename(&published, folder.join("moved")).unwrap();
        let next = reserve(&folder, "a.txt");
        file.discard().unwrap();
        assert_eq!(next.size().unwrap(), 0);
        assert_eq!(fs::read(folder.join("moved")).unwrap(), b"abc");
    }

    #[test]
    fn publishing_waits_for_the_writes_under_way() {
        const STREAMS: u64 = 8;
        const PIECE: usize = 256 * 1024;
        let folder = TestFolder::new();
        for _ in 0..10 {
            let file = reserve(&folder, "a.bin");
            let ready = Barrier::new(STREAMS as usize + 1);
            let (written, published) = thread::scope(|scope| {
                let threads: Vec<_> = (0..STREAMS)
                    .map(|stream| {
                        let (file, ready) = (&file, &ready);
                        scope.spawn(move || {
                            let data = vec![stream as u8 + 1; PIECE];
                            ready.wait();
                            file.write_at(stream * PIECE as u64, &data).is_ok()
                        })
                    })
                    .collect();
                ready.wait();
                let published = file.publish(None, save_nothing).unwrap();
                let written: Vec<bool> = threads
                    .into_iter()
                    .map(|thread| thread.join().unwrap())
                    .collect();
                (written, published)
            });
            // Every write either was in the file before it was published, or was refused.
            let content = fs::read(published).unwrap();
            for (stream, written) in written.into_iter().enumerate() {
                let piece = content.get(stream * PIECE..(stream + 1) * PIECE);
                let whole = piece.is_some_and(|piece| piece.iter().all(|b| *b == stream as u8 + 1));
                let none = piece.is_none_or(|piece| piece.iter().all(|b| *b == 0));
                assert!(if written { whole } else { none });
            }
        }
    }

    #[test]
    fn a_rename_held_up_by_an_antivirus_is_tried_again() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.write_at(0, b"abc").unwrap();
        let mut saves = 0;
        let scanning = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ_WRITE)
            .open(file.path())
            .unwrap();
        let released = AtomicBool::new(false);
        let published = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(600));
                released.store(true, Ordering::SeqCst);
                drop(scanning);
            });
            file.publish(Some(3), |_| {
                saves += 1;
                Ok(())
            })
            .unwrap()
        });
        assert!(released.load(Ordering::SeqCst));
        assert_eq!(saves, 1);
        assert_eq!(published, folder.join("a.txt"));
    }

    #[test]
    fn a_file_held_for_good_fails_after_a_few_seconds_and_can_be_tried_again() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        let hold = || {
            OpenOptions::new()
                .read(true)
                .share_mode(SHARE_READ_WRITE)
                .open(file.path())
                .unwrap()
        };
        let held = hold();
        let started = Instant::now();
        let error = file.publish(None, save_nothing).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let error = file.discard().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let took = started.elapsed();
        assert!(took > Duration::from_secs(6) && took < Duration::from_secs(20));
        // Meanwhile the download itself isn't disturbed.
        file.write_at(0, b"abc").unwrap();
        file.sync().unwrap();
        drop(held);
        file.discard().unwrap();
        assert!(folder.names().is_empty());
    }

    #[test]
    fn only_the_same_file_is_opened_again() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        file.write_at(0, b"abc").unwrap();
        let (path, identity) = (file.path().to_owned(), *file.identity());
        drop(file);
        assert_closed(&path);

        let again = PartialFile::open(&path, &identity).unwrap();
        assert_eq!(again.destination(), folder.join("a.txt"));
        again.write_at(3, b"d").unwrap();
        assert_eq!(read(&again, 0, 10), b"abcd");
        drop(again);

        let not_ours = |path: &Path| {
            let error = PartialFile::open(path, &identity).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::FileNotFound);
        };
        fs::rename(&path, folder.join("moved.multi")).unwrap();
        not_ours(&path);
        fs::write(&path, "abcd").unwrap();
        not_ours(&path);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        not_ours(&path);
        fs::remove_dir(&path).unwrap();
        junction(&path, folder.path());
        not_ours(&path);
    }

    #[test]
    fn two_openers_of_one_partial() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "x.bin");
        let (path, identity) = (file.path().to_owned(), *file.identity());
        let second = PartialFile::open(&path, &identity).unwrap_err();
        assert!(second.user_text().contains("another copy of Multi Streams"));
        file.write_at(0, b"aaaa").unwrap();
        // Nor may another program's be taken over while it writes.
        assert!(is_being_written(&path).unwrap());
        let published = file.publish(None, save_nothing).unwrap();
        assert!(!is_being_written(&published).unwrap());
        assert_eq!(fs::read(published).unwrap(), b"aaaa");
        assert!(is_being_written(&path).is_err());
    }

    #[test]
    fn a_damaged_record_never_leads_to_another_kind_of_file() {
        let folder = TestFolder::new();
        let path = folder.join("thesis.docx");
        fs::write(&path, "years of work").unwrap();
        let identity = identity_of(&path).unwrap();
        for path in [
            path.as_path(),
            Path::new("thesis.docx.multi"),
            Path::new(r"\a.multi"),
            Path::new("C:a.multi"),
            Path::new(""),
            Path::new(r"C:\"),
            &folder.join(".multi"),
            &folder.join(r"x.multi\.."),
        ] {
            let error = PartialFile::open(path, &identity).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidRequest, "{path:?}");
        }
        assert_eq!(fs::read(&path).unwrap(), b"years of work");
        let name = SafeFileName::new("a");
        assert!(PartialFile::reserve(Path::new("downloads"), &name).is_err());
    }

    #[test]
    fn discarding_spares_a_file_that_took_the_name() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        fs::rename(file.path(), folder.join("kept")).unwrap();
        fs::write(file.path(), "theirs").unwrap();
        assert_eq!(file.sync().unwrap_err().kind(), ErrorKind::FileNotFound);
        file.discard().unwrap();
        file.discard().unwrap();
        assert_eq!(folder.names(), ["a.txt.multi", "kept"]);
        assert_eq!(fs::read(file.path()).unwrap(), b"theirs");
    }

    #[test]
    fn a_read_only_partial_file_can_still_be_discarded() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.txt");
        let mut permissions = fs::metadata(file.path()).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(file.path(), permissions).unwrap();
        file.discard().unwrap();
        assert!(folder.names().is_empty());
    }

    #[test]
    fn a_file_written_in_place_stays_where_it_is() {
        let folder = TestFolder::new();
        fs::write(folder.join("a.iso"), "theirs").unwrap();
        let name = SafeFileName::new("a.iso");
        let file = PartialFile::reserve_in_place(folder.path(), &name).unwrap();
        assert_eq!(file.path(), folder.join("a (1).iso"));
        file.write_at(0, b"abc").unwrap();
        let mut saved = None;
        let published = file
            .publish(Some(3), |path| {
                saved = Some(path.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(saved.as_deref(), Some(published.as_path()));
        assert_eq!(published, file.path());

        let identity = *file.identity();
        drop(file);
        let again = PartialFile::open_in_place(&published, &identity).unwrap();
        again.discard().unwrap();
        assert_eq!(folder.names(), ["a.iso"]);
    }

    #[test]
    fn an_emptied_file_keeps_nothing_of_what_was_there() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.bin");
        file.write_at(0, &bytes(0, LENGTH)).unwrap();
        file.empty().unwrap();
        assert_eq!(file.size().unwrap(), 0);
        file.write_at(0, b"abc").unwrap();
        let published = file.publish(None, save_nothing).unwrap();
        assert_eq!(fs::read(published).unwrap(), b"abc");
        assert!(file.empty().is_err(), "it is no longer ours to change");
    }

    #[test]
    fn a_drive_that_cannot_tell_its_files_apart_is_left_as_it_was() {
        let folder = TestFolder::new();
        let path = folder.join("a.bin.multi");
        let made = create_with(&path, |_| Err(io::ErrorKind::Unsupported.into()));
        assert_eq!(
            made.err().map(|e| e.kind()),
            Some(io::ErrorKind::Unsupported)
        );
        assert_eq!(folder.names(), Vec::<String>::new());
    }

    #[test]
    fn a_path_longer_than_the_old_limit_works() {
        let folder = TestFolder::new();
        let deep = folder.join(&"d".repeat(200)).join("e".repeat(200));
        let file = PartialFile::reserve(&deep, &SafeFileName::new(&"n".repeat(300))).unwrap();
        file.write_at(0, b"abc").unwrap();
        file.sync().unwrap();
        let published = file.publish(Some(3), save_nothing).unwrap();
        assert_eq!(fs::read(&published).unwrap(), b"abc");
        assert!(crate::space::free_space(&deep).unwrap() > 0);
    }

    #[test]
    fn debug_output_names_no_file() {
        let folder = TestFolder::new();
        let file = reserve(&folder, "private name.txt");
        assert!(!format!("{file:?}").contains("private"));
    }

    /// `cargo test --release -p multi-streams-fsio -- --ignored --nocapture speed`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn speed_of_128_streams() {
        const STREAMS: usize = 128;
        const BLOCK: usize = 8 << 20;
        let folder = TestFolder::new();
        let file = reserve(&folder, "a.bin");
        let data = bytes(0, 128 * 1024);
        let started = Instant::now();
        thread::scope(|scope| {
            for stream in 0..STREAMS {
                let (file, data) = (&file, &data);
                scope.spawn(move || {
                    for at in (0..BLOCK).step_by(data.len()) {
                        file.write_at((stream * BLOCK + at) as u64, data).unwrap();
                    }
                });
            }
        });
        let took = started.elapsed().as_secs_f64();
        println!("{HANDLES} handles: {:.0} MB/s", (STREAMS * 8) as f64 / took);
    }
}
