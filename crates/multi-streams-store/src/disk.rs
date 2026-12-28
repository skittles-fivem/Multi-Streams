//! The few file operations everything here is made of, behind a trait so that tests can stop at
//! any one of them.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use multi_streams_types::error::is_held;

use crate::win;

pub(crate) struct Entry {
    pub name: OsString,
    pub is_folder: bool,
}

pub(crate) trait Disk: Send + Sync {
    /// `FileTooLarge` for one of more than `most` bytes: it is damage, and isn't read into memory.
    fn read(&self, path: &Path, most: u64) -> io::Result<Vec<u8>>;
    fn list(&self, folder: &Path) -> io::Result<Vec<Entry>>;
    fn make_folder(&self, path: &Path) -> io::Result<()>;
    /// Creates or empties the file and writes it. It may still only be in the system's memory.
    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// Writes at the end of the file, which is made if need be, but not its folder. It may still
    /// only be in the system's memory.
    fn append(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// Returns once the file's contents are on the disk itself.
    fn flush(&self, path: &Path) -> io::Result<()>;
    /// Replaces a file at `to`.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// `AlreadyExists` if anything is at `to`.
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// With all that is in it. A link in it is removed, not followed.
    fn remove_folder(&self, path: &Path) -> io::Result<()>;
    fn wait(&self, time: Duration);
}

pub(crate) struct SystemDisk;

impl Disk for SystemDisk {
    fn read(&self, path: &Path, most: u64) -> io::Result<Vec<u8>> {
        let file = File::open(path)?;
        let too_large = || io::Error::from(io::ErrorKind::FileTooLarge);
        let size = file.metadata()?.len();
        if size > most {
            return Err(too_large());
        }
        let mut bytes = Vec::with_capacity(usize::try_from(size).map_err(|_| too_large())?);
        // It may grow while it is read.
        file.take(most + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > most {
            return Err(too_large());
        }
        Ok(bytes)
    }

    fn list(&self, folder: &Path) -> io::Result<Vec<Entry>> {
        let entry = |entry: io::Result<fs::DirEntry>| {
            let entry = entry?;
            Ok(Entry {
                name: entry.file_name(),
                // Not so for a link to one.
                is_folder: entry.file_type()?.is_dir(),
            })
        };
        fs::read_dir(folder)?.map(entry).collect()
    }

    fn make_folder(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        File::create(path)?.write_all(bytes)
    }

    fn append(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = OpenOptions::new().append(true).create(true).open(path)?;
        file.write_all(bytes)
    }

    fn flush(&self, path: &Path) -> io::Result<()> {
        // Windows flushes the file, whichever handle wrote it.
        OpenOptions::new().write(true).open(path)?.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        win::rename_new(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_folder(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }

    fn wait(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// How often an operation is tried while another program holds the file: antivirus, indexers and
/// sync clients do for a moment. The waits grow by 50 ms each: half a second in all.
pub(crate) const TRIES: u32 = 5;
/// For a manifest, where a failed save can cost progress: 2.75 seconds in all.
pub(crate) const MANIFEST_TRIES: u32 = 11;

pub(crate) fn retry<T>(
    disk: &dyn Disk,
    tries: u32,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut tried = 1;
    loop {
        match operation() {
            Err(error) if tried < tries && is_held(&error) => {
                disk.wait(Duration::from_millis(50) * tried);
                tried += 1;
            }
            done => return done,
        }
    }
}

/// Puts `bytes` at `path` by way of a file beside it. Whenever it stops, `path` has
/// its old contents or all of the new ones: the flush keeps a power cut from leaving a renamed
/// file whose contents never reached the disk.
pub(crate) fn replace_file(
    disk: &dyn Disk,
    path: &Path,
    bytes: &[u8],
    tries: u32,
) -> io::Result<()> {
    write_beside(disk, path, bytes, tries, |temporary| {
        retry(disk, tries, || disk.rename(temporary, path))
    })
}

/// Puts `bytes` at the first free of `names`, all in the folder of `path`. Replaces nothing.
pub(crate) fn write_to_free(
    disk: &dyn Disk,
    path: &Path,
    names: impl IntoIterator<Item = PathBuf>,
    bytes: &[u8],
) -> io::Result<()> {
    write_beside(disk, path, bytes, TRIES, |temporary| {
        move_to_free(disk, temporary, names).map(|_| ())
    })
}

/// Writes and flushes a new file beside `path`, for `place` to rename.
fn write_beside(
    disk: &dyn Disk,
    path: &Path,
    bytes: &[u8],
    tries: u32,
    place: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = &new_temporary(path);
    if let Some(folder) = path.parent() {
        disk.make_folder(folder)?;
    }
    let done = retry(disk, tries, || disk.write(temporary, bytes))
        .and_then(|()| retry(disk, tries, || disk.flush(temporary)))
        .and_then(|()| place(temporary));
    if done.is_err() {
        // Only litter if it stays: the next launch clears it.
        let _ = disk.remove_file(temporary);
    }
    done
}

/// A name no other save has, in this process or in another one running by mistake: neither can
/// write into the other's file, or put it in place half written.
fn new_temporary(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!("{name}.{}-{number}.tmp", std::process::id()))
}

/// Whether `name` is one a save of `file` has given a temporary file: as above, or without the
/// number, as the original and earlier versions did.
pub(crate) fn is_temporary(name: &str, file: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    name.strip_prefix(file)
        .and_then(|name| name.strip_suffix(".tmp"))
        .is_some_and(|made_by| {
            let made_by = made_by.strip_prefix('.').unwrap_or(made_by);
            let (process, number) = made_by.split_once('-').unwrap_or((made_by, "0"));
            made_by.is_empty() || (digits(process) && digits(number))
        })
}

/// Fails if a link stands where a folder of ours should be, as what is behind it isn't ours.
/// Nothing being there is fine.
pub(crate) fn refuse_link(folder: &Path) -> io::Result<()> {
    match fs::symlink_metadata(folder) {
        Ok(found) if !found.is_dir() => Err(io::Error::other(
            "A link or a file is where a folder of Multi Streams’s should be",
        )),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Moves a file or folder to the first free of `names`, in order. Replaces nothing.
pub(crate) fn move_to_free(
    disk: &dyn Disk,
    from: &Path,
    names: impl IntoIterator<Item = PathBuf>,
) -> io::Result<PathBuf> {
    for to in names {
        match fs::symlink_metadata(&to) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => continue,
        }
        match retry(disk, TRIES, || disk.rename_new(from, &to)) {
            Ok(()) => return Ok(to),
            // Another process has just taken it.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}
