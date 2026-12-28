//! Files that are sent: the user's own.
//!
//! Nothing here can write, rename or delete. Every handle is opened for reading alone, so that not
//! even a mistake elsewhere could change a file through one.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::remote::{MOST_DEPTH, MOST_ENTRIES, RemoteName};
use multi_streams_types::upload::{LeftOut, SourceFile};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::{disk, win};

/// A file open for sending. While it is, others can read it, but not change, rename or delete it.
///
/// Blocks, as everything here: a file that is only in the cloud can take minutes to come.
#[derive(Debug)]
pub struct UploadSource {
    file: File,
    seen: SourceFile,
}

impl UploadSource {
    /// [`ErrorKind::SourceInUse`] if another program has it open for writing, and
    /// [`ErrorKind::SourceMissing`] if it isn't there. A link is followed. Not for a folder.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let mut options = OpenOptions::new();
        let options = options.read(true).share_mode(FILE_SHARE_READ);
        let file = options.open(path).map_err(|error| failed(path, &error))?;
        let seen = describe(path, &file)?;
        Ok(Self { file, seen })
    }

    /// The file as it is now. It stays so for as long as this is open.
    pub fn info(&self) -> &SourceFile {
        &self.seen
    }

    /// Fills `buffer` from `offset` on. Fewer bytes than asked for only at the end of the file.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, Error> {
        disk::read_at(&self.file, offset, buffer).map_err(|error| Error::from_source(&error))
    }
}

/// What is at `path` now, also while another program writes to it. For looking before and between
/// runs.
pub fn look(path: &Path) -> Result<SourceFile, Error> {
    let mut options = OpenOptions::new();
    let options = options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    let file = options.open(path).map_err(|error| failed(path, &error))?;
    describe(path, &file)
}

fn failed(path: &Path, error: &io::Error) -> Error {
    // Windows says "access denied" of a folder.
    match path.is_dir() {
        true => not_a_file(),
        false => Error::from_source(error),
    }
}

fn not_a_file() -> Error {
    Error::new(ErrorKind::InvalidRequest, "That is a folder, not a file.")
}

fn describe(path: &Path, file: &File) -> Result<SourceFile, Error> {
    let read = || -> io::Result<_> { Ok((win::info(file)?, win::times(file)?)) };
    let (info, (modified, changed)) = read().map_err(|error| Error::from_source(&error))?;
    let info_of = disk::Info::of(file).map_err(|error| Error::from_source(&error))?;
    if info_of.is_folder() {
        return Err(not_a_file());
    }
    Ok(SourceFile {
        path: path.to_owned(),
        identity: info_of.identity,
        size: info.size,
        modified,
        changed,
    })
}

/// One file in a folder that is to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundFile {
    pub source: SourceFile,
    /// The folders it is in, from the one that was picked, which isn't among them.
    pub folders: Vec<RemoteName>,
    pub name: RemoteName,
}

/// Everything in a folder, as it was at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderContents {
    /// Parents before children, empty ones too. Each from the folder that was picked.
    pub folders: Vec<Vec<RemoteName>>,
    pub files: Vec<FoundFile>,
    pub left_out: Vec<LeftOut>,
}

/// Lists a folder and all in it. Links and junctions aren't followed, but named in `left_out`, as is
/// what can't be read or sent under its name. Refused if there is more than an upload may hold.
pub fn read_folder(folder: &Path) -> Result<FolderContents, Error> {
    let refused = |what: &str| Err(Error::new(ErrorKind::InvalidRequest, what));
    let mut found = FolderContents::default();
    let mut waiting: Vec<(PathBuf, Vec<RemoteName>)> = vec![(folder.to_owned(), Vec::new())];
    let mut count = 0;
    let leave_out = |found: &mut FolderContents, path: PathBuf, why: &str| {
        found.left_out.push(LeftOut {
            path,
            why: why.into(),
        });
    };
    while let Some((folder, at)) = waiting.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if at.is_empty() => return Err(Error::from_source(&error)),
            Err(error) => {
                let why = Error::from_source(&error);
                leave_out(&mut found, folder, why.user_text());
                continue;
            }
        };
        let mut names = Vec::new();
        for entry in entries {
            names.push(entry.map_err(|error| Error::from_source(&error))?);
        }
        names.sort_by_key(|entry| entry.file_name());
        let mut folders = Vec::new();
        for entry in names {
            count += 1;
            if count > MOST_ENTRIES {
                return refused("There are too many files in this folder. Send it in parts.");
            }
            let path = entry.path();
            let name = entry.file_name().to_str().and_then(RemoteName::new);
            let Some(name) = name else {
                leave_out(&mut found, path, "No server can take its name.");
                continue;
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    let why = Error::from_source(&error);
                    leave_out(&mut found, path, why.user_text());
                    continue;
                }
            };
            if kind.is_symlink() {
                leave_out(&mut found, path, "Links aren’t followed.");
            } else if kind.is_dir() {
                let mut inside = at.clone();
                inside.push(name);
                if inside.len() >= MOST_DEPTH {
                    return refused("There are too many folders inside each other in this folder.");
                }
                found.folders.push(inside.clone());
                folders.push((path, inside));
            } else {
                match look(&path) {
                    Ok(source) => found.files.push(FoundFile {
                        source,
                        folders: at.clone(),
                        name,
                    }),
                    Err(why) => leave_out(&mut found, path, why.user_text()),
                }
            }
        }
        waiting.extend(folders.into_iter().rev());
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::{TestFolder, junction};
    use multi_streams_types::upload::SameSource;

    #[test]
    fn a_source_is_read_and_cannot_be_changed_meanwhile() {
        let folder = TestFolder::new();
        let path = folder.join("a.pkg");
        fs::write(&path, "0123456789").unwrap();
        let source = UploadSource::open(&path).unwrap();
        assert_eq!(source.info().size, 10);
        assert!(source.info().changed.is_some());
        let mut buffer = [0; 8];
        assert_eq!(source.read_at(4, &mut buffer).unwrap(), 6);
        assert_eq!(&buffer[..6], b"456789");
        // Others may read it, and nothing else.
        assert!(fs::read(&path).is_ok());
        assert!(fs::write(&path, "x").is_err());
        assert!(fs::rename(&path, folder.join("b")).is_err());
        assert!(fs::remove_file(&path).is_err());
        assert_eq!(look(&path).unwrap(), *source.info());
        drop(source);
        assert_eq!(fs::read(&path).unwrap(), b"0123456789");
        fs::rename(&path, folder.join("b")).unwrap();
    }

    #[test]
    fn a_source_that_is_being_written_missing_or_a_folder_says_so() {
        let folder = TestFolder::new();
        let path = folder.join("a.pkg");
        let kind = |path: &Path| UploadSource::open(path).map_err(|error| error.kind()).err();
        assert_eq!(kind(&path), Some(ErrorKind::SourceMissing));
        assert_eq!(kind(folder.path()), Some(ErrorKind::InvalidRequest));
        let writer = File::create(&path).unwrap();
        assert_eq!(kind(&path), Some(ErrorKind::SourceInUse));
        // It can still be looked at.
        assert_eq!(look(&path).unwrap().size, 0);
        drop(writer);
        assert_eq!(kind(&path), None);
    }

    #[test]
    fn a_source_written_again_or_replaced_is_noticed() {
        let folder = TestFolder::new();
        let path = folder.join("a.pkg");
        fs::write(&path, "0123456789").unwrap();
        let was = look(&path).unwrap();
        assert_eq!(was.compare(&look(&path).unwrap()), SameSource::Yes);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "9876543210").unwrap();
        assert_eq!(
            was.compare(&look(&path).unwrap()),
            SameSource::CompareHashes
        );
        // Another file of the same name and size.
        fs::rename(&path, folder.join("old")).unwrap();
        fs::write(&path, "0123456789").unwrap();
        assert_eq!(was.compare(&look(&path).unwrap()), SameSource::No);
    }

    #[test]
    fn a_folder_is_listed_without_following_links() {
        let folder = TestFolder::new();
        let outside = TestFolder::new();
        fs::write(outside.join("secret"), "x").unwrap();
        fs::create_dir_all(folder.join("b/empty")).unwrap();
        fs::write(folder.join("z"), "zz").unwrap();
        fs::write(folder.join("b/a"), "a").unwrap();
        junction(&folder.join("link"), outside.path());
        let found = read_folder(folder.path()).unwrap();
        let text = |parts: &[RemoteName]| -> String {
            let parts: Vec<_> = parts.iter().map(|part| part.text()).collect();
            parts.join("/")
        };
        let folders: Vec<_> = found.folders.iter().map(|at| text(at)).collect();
        assert_eq!(folders, ["b", "b/empty"]);
        let files: Vec<_> = found
            .files
            .iter()
            .map(|file| (text(&file.folders), file.name.to_string(), file.source.size))
            .collect();
        let expected = [("".into(), "z".into(), 2), ("b".into(), "a".into(), 1)];
        assert_eq!(files, expected);
        assert_eq!(found.left_out.len(), 1);
        assert_eq!(found.left_out[0].path, folder.join("link"));
        let missing = read_folder(&folder.join("none")).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::SourceMissing);
    }
}
