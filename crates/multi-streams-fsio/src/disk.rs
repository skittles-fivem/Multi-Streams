//! Opening, writing and deleting with the checks everything here needs.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::OwnedHandle;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use multi_streams_types::error::is_held;
use multi_streams_types::identity::FileIdentity;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::win;

/// How long to go on trying while something else, usually an antivirus scanning a new file, has
/// it open.
const HELD_FOR: Duration = Duration::from_secs(5);

/// Reading and writing, and nothing Windows would refuse a file for that the download needs.
pub const READ_WRITE: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
/// Renaming and deleting.
pub const REMOVE: u32 = DELETE | FILE_READ_ATTRIBUTES;

/// What is at a path.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub identity: FileIdentity,
    pub links: u32,
    pub size: u64,
    attributes: u32,
    reparse_tag: u32,
}

impl Info {
    pub fn of(file: &File) -> io::Result<Self> {
        let raw = win::info(file)?;
        Ok(Self {
            identity: FileIdentity::new(raw.volume, raw.file),
            links: raw.links,
            size: raw.size,
            attributes: raw.attributes,
            reparse_tag: raw.reparse_tag,
        })
    }

    pub fn is_folder(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    fn is_reparse_point(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    /// Whether opening it could lead somewhere else: a symbolic link, a junction, a mounted drive
    /// or any other kind we don't know to be harmless.
    pub fn is_link(&self) -> bool {
        self.is_reparse_point() && !holds_its_own_data(self.reparse_tag)
    }
}

/// The reparse points that are ordinary files or folders kept in a special way.
fn holds_its_own_data(tag: u32) -> bool {
    const ONEDRIVE: u32 = 0x8000_0021;
    const DEDUPLICATED: u32 = 0x8000_0013;
    const COMPRESSED: u32 = 0x8000_0017;
    // OneDrive and other cloud folders: 0x9000001A to 0x9000F01A, by their settings.
    const CLOUD: u32 = 0x9000_001A;
    tag & 0xFFFF_0FFF == CLOUD || matches!(tag, ONEDRIVE | DEDUPLICATED | COMPRESSED)
}

/// Looks at what is at `path` itself, without following it if it is a link. Works even while
/// another program keeps the file to itself.
pub fn look(path: &Path) -> io::Result<Info> {
    Info::of(
        &OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?,
    )
}

/// Opens the file or folder that `seen` was a look at, or fails if another has taken its place.
pub fn open_seen(path: &Path, access: u32, seen: &Info) -> io::Result<File> {
    // A cloud file has to be opened in the ordinary way, for its contents to be fetched.
    let flags = if seen.is_reparse_point() {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };
    let mut options = OpenOptions::new();
    options.access_mode(access).custom_flags(flags);
    let file = while_held(|| options.open(path))?;
    if Info::of(&file)?.identity == seen.identity {
        Ok(file)
    } else {
        Err(replaced())
    }
}

/// Opens a folder so that nobody can rename, delete or replace it until this is dropped.
pub fn hold_folder(path: &Path) -> io::Result<(File, Info)> {
    let mut options = OpenOptions::new();
    options
        // Merely looking at its attributes would not make Windows honour the sharing below.
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let folder = while_held(|| options.open(path))?;
    let info = Info::of(&folder)?;
    Ok((folder, info))
}

/// Creates a file to write to. Fails with `AlreadyExists` if anything, a link included, has the
/// name.
pub fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

/// Creates a file as [`create_new`] does, with a mark that says whose it is (see [`mark_of`]) if the
/// drive can keep one. If the app dies first there is no file: never one without its mark.
pub fn create_marked(path: &Path, mark: impl Fn(&Info) -> String) -> io::Result<(File, Info)> {
    let created = OpenOptions::new()
        .write(true)
        .access_mode(READ_WRITE | REMOVE)
        // Gone with the app, until it is told to stay.
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .create_new(true)
        .open(path);
    match created {
        Ok(file) => {
            win::set_sparse(&file);
            let seen = Info::of(&file)?;
            // Without one the file is known by its identity alone, once that is saved.
            let _ = fs::write(mark_at(path), mark(&seen));
            if win::keep_when_closed(&file).is_ok() {
                // One without the right to delete, which would keep other programs from opening it.
                return Ok((open_seen(path, READ_WRITE, &seen)?, seen));
            }
        }
        Err(error) if win::is_unsupported(&error) => {}
        Err(error) => return Err(error),
    }
    let file = create_new(path)?;
    win::set_sparse(&file);
    let seen = Info::of(&file)?;
    let _ = fs::write(mark_at(path), mark(&seen));
    Ok((file, seen))
}

/// The mark is in an NTFS stream of the file, beside its contents: it goes where the file goes.
fn mark_at(path: &Path) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(":multistreams");
    path.into()
}

/// The file's mark, if it has one that can be read.
pub fn mark_of(path: &Path) -> Option<String> {
    const LONGEST: u64 = 300;
    let mut mark = String::new();
    let file = File::open(mark_at(path)).ok()?;
    file.take(LONGEST).read_to_string(&mut mark).ok()?;
    Some(mark)
}

/// Takes the mark off a finished file. Best effort, as it does no harm.
pub fn remove_mark(path: &Path) {
    let _ = fs::remove_file(mark_at(path));
}

/// Has Windows treat the file as one from the internet, as browsers do: it then checks a program
/// before it runs, and opens documents protected. Best effort, as not every drive can keep it.
pub fn mark_as_downloaded(path: &Path) {
    let mut path = path.as_os_str().to_owned();
    path.push(":Zone.Identifier");
    // Without where it came from, which can hold a login.
    let _ = fs::write(path, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Keeps every other copy of the app, and the rest of this one, from opening the same download
/// until the result is dropped.
pub fn hold_alone(identity: &FileIdentity) -> io::Result<OwnedHandle> {
    let name = format!("Multi-Streams-{}-{}", identity.volume(), identity.file());
    win::take_name(&name)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::ResourceBusy,
            "This download’s files are in use by another copy of Multi Streams.",
        )
    })
}

/// Whether the drive or share that `path` is on is there. If not, nothing is known of the file.
pub fn drive_is_there(path: &Path) -> bool {
    let root = path.ancestors().last().unwrap_or(path);
    fs::symlink_metadata(root).is_ok()
}

pub fn drive_is_gone() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "The drive with this download isn’t connected. Connect it and try again.",
    )
}

pub fn replaced() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "another file has taken the place of the download's own",
    )
}

pub fn exists(path: &Path) -> io::Result<bool> {
    // Not `look`, which needs more rights than listing the folder does.
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Deletes the file or empty folder that `seen` was a look at, and nothing that took its place.
pub fn delete_seen(path: &Path, seen: &Info) -> io::Result<()> {
    let file = open_seen(path, REMOVE, seen)?;
    while_held(|| win::delete(&file))
}

/// Goes on trying for a few seconds while something else has the file open.
pub fn while_held<T>(mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + HELD_FOR;
    let mut pause = Duration::from_millis(10);
    loop {
        match action() {
            Err(error) if is_held(&error) && Instant::now() + pause < deadline => {
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(250));
            }
            result => return result,
        }
    }
}

/// Refuses positions no file can have. The highest numbers also mean something else to Windows:
/// "at the end" and "where the last write stopped".
fn check_range(offset: u64, length: usize) -> io::Result<()> {
    let fits = u64::try_from(length)
        .ok()
        .and_then(|length| offset.checked_add(length))
        .is_some_and(|end| i64::try_from(end).is_ok());
    if fits {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "a position past the end of any file",
        ))
    }
}

/// Writes all of `data` at `offset`. Other threads may use the same file at once, as every write
/// says where it goes.
pub fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    check_range(offset, data.len())?;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                offset += written as u64;
                data = data.get(written..).unwrap_or_default();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Fills `buffer` from `offset`; how many bytes there were before the file's end.
pub fn read_at(file: &File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
    check_range(offset, buffer.len())?;
    let mut read = 0;
    while let Some(rest) = buffer.get_mut(read..).filter(|rest| !rest.is_empty()) {
        match file.seek_read(rest, offset + read as u64) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;
    use std::os::windows::fs::MetadataExt;
    use std::process::Command;

    fn is_sparse(path: &Path) -> bool {
        fs::metadata(path).unwrap().file_attributes() & 0x200 != 0
    }

    // e2e/sparseFile.spec.ts

    #[test]
    fn a_staging_file_on_ntfs_is_sparse_so_a_write_far_into_it_zeroes_nothing_first() {
        let folder = TestFolder::new();
        let path = folder.join("sparse.multi");
        let file = create_new(&path).unwrap();
        assert!(!is_sparse(&path));
        assert!(win::set_sparse(&file));
        assert!(is_sparse(&path));

        // Asked of Windows' own tool too, whatever language it answers in.
        let layout = |path: &Path| {
            let output = Command::new("fsutil")
                .args(["sparse", "queryrange"])
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        write_all_at(&file, 1 << 30, b"end").unwrap();
        file.sync_all().unwrap();
        // The only stretch on the disk starts at the write, 1 GiB in.
        let ranges = layout(&path);
        assert!(ranges.contains("0x40000000"), "{ranges}");
        assert_eq!(ranges.matches("0x").count(), 2, "{ranges}");
    }

    #[test]
    fn a_file_that_cannot_be_sparse_is_used_as_it_is() {
        let folder = TestFolder::new();
        let path = folder.join("a");
        fs::write(&path, "abc").unwrap();
        // Refused, as a drive without sparse files refuses.
        assert!(!win::set_sparse(&File::open(&path).unwrap()));
        assert!(!is_sparse(&path));
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        write_all_at(&file, 5, b"z").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"abc\0\0z");
    }

    #[test]
    fn only_reparse_points_that_hold_their_own_data_are_let_through() {
        for tag in [0x9000_001A, 0x9000_601A, 0x9000_F01A, 0x8000_0021] {
            assert!(holds_its_own_data(tag), "{tag:x}");
        }
        // Junction, symbolic link, a Linux link, an app's stand-in, and an unknown one.
        for tag in [0xA000_0003, 0xA000_000C, 0xA000_001D, 0x8000_001B, 0, 1] {
            assert!(!holds_its_own_data(tag), "{tag:x}");
        }
    }

    #[test]
    fn a_marked_file_is_an_ordinary_one_with_a_mark_that_goes_where_it_goes() {
        let folder = TestFolder::new();
        let (path, moved) = (folder.join("a"), folder.join("b"));
        let (file, seen) = create_marked(&path, |seen| format!("{:?}", seen.identity)).unwrap();
        assert!(create_marked(&path, |_| String::new()).is_err());
        write_all_at(&file, 0, b"abc").unwrap();
        assert!(is_sparse(&path));
        // Any program can open it meanwhile.
        let shares_no_delete = OpenOptions::new().read(true).share_mode(3).open(&path);
        drop((shares_no_delete.unwrap(), file));
        assert_eq!(look(&path).unwrap().identity, seen.identity);
        fs::rename(&path, &moved).unwrap();
        assert_eq!(mark_of(&moved), Some(format!("{:?}", seen.identity)));
        remove_mark(&moved);
        assert_eq!(mark_of(&moved), None);
        assert_eq!(fs::read(&moved).unwrap(), b"abc");
        assert_eq!(folder.names(), ["b"]);
    }

    #[test]
    fn a_drive_that_is_gone_is_told_from_a_file_that_is() {
        let folder = TestFolder::new();
        assert!(drive_is_there(&folder.join(r"gone\gone")));
        let gone = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a\b";
        assert!(!drive_is_there(Path::new(gone)));
    }

    #[test]
    fn positions_no_file_has_are_refused() {
        let folder = TestFolder::new();
        let path = folder.join("a");
        let file = create_new(&path).unwrap();
        write_all_at(&file, 0, b"abc").unwrap();
        // The last two would otherwise append, and carry on from the last write.
        for offset in [i64::MAX as u64, 1 << 63, u64::MAX - 1, u64::MAX] {
            assert!(write_all_at(&file, offset, b"x").is_err());
            assert!(read_at(&file, offset, &mut [0]).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        // A position a file could have, but not on this drive.
        assert!(write_all_at(&file, (i64::MAX - 1) as u64, b"x").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"abc");
    }

    #[test]
    fn deleting_spares_a_file_that_took_the_place() {
        let folder = TestFolder::new();
        let path = folder.join("a");
        fs::write(&path, "ours").unwrap();
        let seen = look(&path).unwrap();
        fs::rename(&path, folder.join("b")).unwrap();
        fs::write(&path, "theirs").unwrap();
        assert!(delete_seen(&path, &seen).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
    }
}
